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

use crate::response::message_item::MessageItem;
use crate::response::partial_response::PartialResponse;
use async_openai::types::responses::{InputParam, OutputItem, ResponseStreamEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::widgets::Widget;
use ratatui_widgets::paragraph::Paragraph;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

use super::live_markdown::{
    IncrementalMarkdownParagraph, LiveMarkdownJob, LiveMarkdownSnapshot, LiveMarkdownWorker,
};
use super::tool_group::{MEMBER_INDENT, MemberHeader};
use crate::ui::components::messages::pending_message::PendingMessage;
use crate::ui::components::messages::welcome_message::WelcomeMessage;
use crate::ui::markdown_code_block::CodeCopyButton;

pub use crate::execution::ActivePhase;

/// Base rows scrolled per mouse-wheel notch.
const SCROLL_LINES_BASE: usize = 1;
/// Maximum rows per notch when scrolling fast.
const SCROLL_LINES_MAX: usize = 5;
/// Time window (ms) for consecutive scrolls to count as "fast" scrolling.
const SCROLL_ACCEL_WINDOW_MS: u128 = 250;
/// How long (ms) the scrollbar thumb stays visible after the last scroll
/// interaction. It is an overlay on the last content column, so hiding it
/// costs no layout space.
pub(crate) const SCROLLBAR_VISIBLE_MS: u128 = 1200;

/// Field-level helper behind [`ConversationPanel::note_scroll_activity`], so the
/// renderer can mark scroll activity while other fields are mutably borrowed.
pub(crate) fn note_scroll_activity_field(at: &mut Option<std::time::Instant>) {
    *at = Some(std::time::Instant::now());
}

/// Renders one region (a message's vertical extent) into an off-screen buffer
/// and copies the selected rows' text into `lines` (indexed relative to
/// `sel_top`). Regions outside the selection are skipped without rendering.
fn extract_region(
    lines: &mut [String],
    sel: &Selection,
    sel_top: u16,
    top: u16,
    height: u16,
    width: u16,
    render: impl FnOnce(&mut Buffer),
) {
    if height == 0 || lines.is_empty() {
        return;
    }
    let bottom = top.saturating_add(height); // exclusive
    let sel_bottom = sel_top + (lines.len() - 1) as u16;
    if bottom <= sel_top || top > sel_bottom {
        return;
    }
    let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
    render(&mut buf);
    for row in top.max(sel_top)..=(bottom - 1).min(sel_bottom) {
        if let Some((from, to)) = sel.row_range(row, width) {
            lines[(row - sel_top) as usize] = extract_row(&buf, row - top, from, to);
        }
    }
}

/// Reads the text of one buffer row between the inclusive columns `from..=to`,
/// skipping the continuation cells of wide characters.
fn extract_row(buf: &Buffer, row: u16, from: u16, to: u16) -> String {
    let mut out = String::new();
    let mut x = from;
    while x <= to {
        let Some(cell) = buf.cell((x, row)) else {
            break;
        };
        let symbol = cell.symbol();
        out.push_str(symbol);
        x = x.saturating_add(symbol.width().max(1) as u16);
    }
    out.trim_end().to_string()
}

/// Finds the copy button (if any) at the given paragraph-relative position and
/// returns its code content.
fn find_copy_button(buttons: &[CodeCopyButton], row: u16, x: u16) -> Option<String> {
    buttons
        .iter()
        .find(|b| b.row == row && x >= b.x_start && x < b.x_end)
        .map(|b| b.content.clone())
}

fn find_copy_button_bounds(buttons: &[CodeCopyButton], row: u16, x: u16) -> Option<(u16, u16)> {
    buttons
        .iter()
        .find(|button| button.row == row && x >= button.x_start && x < button.x_end)
        .map(|button| (button.x_start, button.x_end))
}

/// Whether an item has collapsible detail the user can click to expand.
pub(crate) fn is_foldable(item: &MessageItem) -> bool {
    if let MessageItem::Input(input) = item {
        return crate::ui::components::messages::recall_message::RecallMessage::from_input(input)
            .is_some();
    }
    matches!(
        item,
        MessageItem::Output(OutputItem::Reasoning(_))
            | MessageItem::Output(OutputItem::FunctionCall(_))
            | MessageItem::ToolOutput { .. }
            | MessageItem::Compacted { .. }
            | MessageItem::PeerExchange { .. }
            | MessageItem::PeerDelegation { .. }
            | MessageItem::Usage(..)
    )
}

/// Cached render output for a single finished message.
///
/// Historical `items` are append-only and never mutate once added, so their
/// markdown is parsed and laid out exactly once and reused across frames. Live
/// Exploring groups have their own revision-keyed cache below.
#[derive(Debug)]
pub(crate) struct CachedParagraph {
    pub paragraph: LiveParagraphContent,
    pub height: u16,
    /// Whether this slot was intentionally hidden when cached. Bridged live
    /// groups temporarily hide their committed members, then reveal them again
    /// if the stream is cancelled before commit.
    pub hidden: bool,
    /// The expand/collapse state this entry was built with, so it can be rebuilt
    /// when the user toggles the item.
    pub expanded: bool,
    /// For tool-call items: whether the matching result was already available
    /// when this entry was built, so it can be rebuilt when the result arrives.
    pub has_output: bool,
    /// Animation modifier applied to a pending tool or tool-group title. This
    /// keeps cached paragraphs stable between animation phase changes.
    pub tool_title_modifier: Modifier,
    /// Clickable copy hotspots for the item's code blocks, relative to the
    /// paragraph's top-left corner.
    pub copy_buttons: Arc<Vec<CodeCopyButton>>,
    /// Whether this history item has collapsible details. Every row in a
    /// foldable item toggles it unless a more specific embedded control wins.
    pub foldable: bool,
    /// True when this entry's paragraph was skipped (only height estimated)
    /// to avoid expensive markdown rendering of far-offscreen items.
    pub lazy: bool,
    /// Present when this cache slot represents a derived tool-call group rather
    /// than its original single history item.
    pub tool_group: Option<CachedToolGroup>,
}

/// Scrolled clones for paragraphs crossing the viewport's top edge. Cloning a
/// very large expanded group every 60 Hz tick would undo the benefit of virtual
/// rendering, so retain one clone per source paragraph at the current offset.
///
/// Entries are keyed by the source Arc's address, so each entry also holds the
/// source itself: while it is alive the allocator cannot hand that address to
/// a rebuilt paragraph (live groups are rebuilt every update), which would
/// otherwise serve the old paragraph's clone — stale text, or only the block
/// background when the old content was shorter than the scroll offset.
#[derive(Debug, Default)]
pub(crate) struct ViewportParagraphCache {
    viewport_top: u16,
    entries: HashMap<(usize, u16), (Arc<Paragraph<'static>>, Arc<Paragraph<'static>>)>,
    used: HashSet<(usize, u16)>,
}

impl ViewportParagraphCache {
    pub(crate) fn begin_frame(&mut self, viewport_top: u16) {
        if self.viewport_top != viewport_top {
            self.viewport_top = viewport_top;
            self.entries.clear();
        }
        self.used.clear();
    }

    pub(crate) fn scrolled(
        &mut self,
        source: &Arc<Paragraph<'static>>,
        offset: u16,
    ) -> Arc<Paragraph<'static>> {
        let source_id = Arc::as_ptr(source) as *const () as usize;
        let key = (source_id, offset);
        self.used.insert(key);
        let entry = self.entries.entry(key).or_insert_with(|| {
            (
                source.clone(),
                Arc::new(source.as_ref().clone().scroll((offset, 0))),
            )
        });
        if !Arc::ptr_eq(&entry.0, source) {
            *entry = (
                source.clone(),
                Arc::new(source.as_ref().clone().scroll((offset, 0))),
            );
        }
        entry.1.clone()
    }

    pub(crate) fn finish_frame(&mut self) {
        self.entries.retain(|key, _| self.used.contains(key));
    }
}

#[derive(Debug)]
pub(crate) struct CachedToolGroup {
    pub key: String,
    /// Captures every view/output state that changes the rendered group.
    pub render_key: String,
    /// Clickable member header rows relative to the cached paragraph.
    pub member_headers: Vec<MemberHeader>,
}

#[derive(Debug)]
pub(crate) struct ToolGroupLayout {
    pub key: String,
    pub top: u16,
    pub bottom: u16,
    pub member_headers: Vec<MemberHeader>,
    /// Live groups use transcript-wide indices so a bridged group can contain
    /// both committed and streaming members. Indices at or above this base map
    /// back to `live_expanded_items`; lower indices are committed items.
    pub live_index_base: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConversationPointerTarget {
    JumpButton,
    Scrollbar,
    GroupHeader {
        live: bool,
        layout: usize,
    },
    GroupMember {
        live: bool,
        layout: usize,
        member: usize,
    },
    HistoryItem {
        index: usize,
    },
    LiveItem {
        index: usize,
    },
    HistoryCopyButton {
        index: usize,
    },
    LiveCopyButton {
        index: usize,
    },
    Image {
        image_id: usize,
    },
    Link {
        fingerprint: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConversationPointerHit {
    pub target: ConversationPointerTarget,
    /// Rectangle in scroll-buffer coordinates; x is relative to `view_area`.
    pub rect: Rect,
}

#[derive(Debug, Clone)]
pub(crate) enum LiveParagraphContent {
    Paragraph(Arc<Paragraph<'static>>),
    Incremental(Arc<IncrementalMarkdownParagraph>),
}

impl LiveParagraphContent {
    pub(crate) fn copy_button(
        &self,
        fallback: &[CodeCopyButton],
        row: u16,
        x: u16,
    ) -> Option<String> {
        match self {
            Self::Paragraph(_) => find_copy_button(fallback, row, x),
            Self::Incremental(paragraph) => paragraph.copy_button(row, x),
        }
    }

    pub(crate) fn copy_button_bounds(
        &self,
        fallback: &[CodeCopyButton],
        row: u16,
        x: u16,
    ) -> Option<(u16, u16)> {
        match self {
            Self::Paragraph(_) => find_copy_button_bounds(fallback, row, x),
            Self::Incremental(paragraph) => paragraph.copy_button_bounds(row, x),
        }
    }
}

pub(crate) type LiveParagraph = (LiveParagraphContent, u16, Arc<Vec<CodeCopyButton>>);
pub(crate) type LiveGroupHeader = Option<(String, Vec<MemberHeader>)>;
pub(crate) type MaterializedLiveCache = (Vec<LiveParagraph>, Vec<LiveGroupHeader>);

/// Stable key used to associate an asynchronous live Markdown result with the
/// corresponding slot in a partial response. Provider output ids are stable
/// within a response; the index fallback keeps synthetic test items (which
/// sometimes omit an id) usable as well.
pub(crate) fn live_message_key(item: &OutputItem, index: usize) -> Option<String> {
    match item {
        OutputItem::Message(message) if !message.id.is_empty() => {
            Some(format!("message:{}", message.id))
        }
        OutputItem::Reasoning(reasoning) => reasoning
            .id
            .as_deref()
            .map(|id| format!("reasoning:{id}"))
            .or_else(|| Some(format!("reasoning-index:{index}"))),
        OutputItem::Message(_) => Some(format!("message-index:{index}")),
        _ => None,
    }
}

/// Namespace a live key by response generation. Provider reasoning ids are
/// usually unique, but synthetic/no-id items fall back to their compact index;
/// without this namespace the first reasoning item of a new turn could reuse
/// the previous turn's front paragraph.
pub(crate) fn live_response_message_key(
    item: &OutputItem,
    index: usize,
    generation: u64,
) -> Option<String> {
    live_message_key(item, index).map(|key| format!("generation:{generation}:{key}"))
}

/// One pre-rendered live slot. Exploring groups retain both outer fold states,
/// so the first click only selects an `Arc` and never parses Markdown.
#[derive(Debug, Clone)]
pub(crate) enum CachedLiveSlot {
    Fixed {
        paragraph: LiveParagraph,
        group_header: LiveGroupHeader,
    },
    Explore {
        group_key: String,
        collapsed: LiveParagraph,
        collapsed_headers: Vec<MemberHeader>,
        expanded: LiveParagraph,
        expanded_headers: Vec<MemberHeader>,
    },
}

/// A complete live Exploring snapshot generated when stream content changes.
/// Timer/animation frames compare cheap revisions before cloning any output
/// items, then materialize the requested fold state from these shared entries.
#[derive(Debug, Clone)]
pub(crate) struct LiveRenderCache {
    pub response_revision: u64,
    pub content_width: u16,
    pub tool_title_modifier: Modifier,
    pub animates_tool_titles: bool,
    pub conversation_len: usize,
    pub conversation_mutation_version: u64,
    pub expanded_items: HashSet<usize>,
    pub live_expanded_items: HashSet<usize>,
    pub bridged_committed_items: HashSet<usize>,
    pub slots: Vec<CachedLiveSlot>,
}

/// A mouse text selection over the conversation, in scroll-buffer coordinates
/// (`(x, y)` where `y` is a row in the full scrolled content, not the screen).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
    /// Screen cell where the press started. The scroll-buffer row may move
    /// while streaming content is rendered, but that must not turn a stationary
    /// press/release into a drag.
    pub screen_anchor: (u16, u16),
    /// True once the mouse moved to a different cell while held down; a press
    /// and release on the same cell is a click, not a selection.
    pub dragging: bool,
}

impl Selection {
    /// Selection endpoints ordered by (row, column): (start, end), inclusive.
    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let (a, h) = (self.anchor, self.head);
        if (a.1, a.0) <= (h.1, h.0) {
            (a, h)
        } else {
            (h, a)
        }
    }

    /// The inclusive x range this selection covers on buffer row `row`.
    pub(crate) fn row_range(&self, row: u16, width: u16) -> Option<(u16, u16)> {
        let ((start_x, start_y), (end_x, end_y)) = self.ordered();
        if row < start_y || row > end_y || width == 0 {
            return None;
        }
        let last = width - 1;
        let from = if row == start_y { start_x } else { 0 };
        let to = if row == end_y { end_x } else { last };
        Some((from.min(last), to.min(last)))
    }
}

/// The outcome of releasing the left mouse button over the conversation.
pub enum SelectionEnd {
    /// The press started outside the panel; nothing to do.
    Ignored,
    /// A click at the scroll-buffer position captured on mouse-down.
    Click { column: u16, row: u16 },
    /// A drag selection finished; contains the selected text.
    Copied(String),
    /// A safe Markdown destination captured at button-down.
    Link(String),
    /// A rendered data-URL image captured at button-down.
    Image(usize),
}

#[derive(Debug, Default)]
pub(crate) struct RenderCache {
    /// The `content_width` the cached paragraphs were laid out for. When the
    /// width changes every entry must be rebuilt.
    pub width: u16,
    /// Parallel to the finished prefix of `items`, indexed identically.
    pub entries: Vec<CachedParagraph>,
    /// The conversation's `mutation_version` the entries were built against.
    /// Appends never bump it (index-keyed entries stay valid), but an in-place
    /// mutation — e.g. the runner folding diagnostics into a tool output —
    /// does, and every entry must be dropped.
    pub seen_mutation_version: u64,
    pub derived: std::sync::Arc<super::ui::HistoryDerived>,
    pub estimates: super::ui::HistoryEstimates,
    pub expanded_items: HashSet<usize>,
}

/// Vertical scroll state for the conversation's virtual canvas.
///
/// Unlike `tui_scrollview::ScrollViewState`, this does not require allocating a
/// backing buffer as tall as the entire conversation. The renderer records the
/// virtual content/page height here and paints only the visible rows.
#[derive(Debug, Default)]
pub(crate) struct ConversationScrollState {
    offset: u16,
    content_height: u16,
    page_height: u16,
}

impl ConversationScrollState {
    pub(crate) fn offset(&self) -> Position {
        Position::new(0, self.offset)
    }

    pub(crate) fn update(&mut self, content_height: u16, page_height: u16) {
        self.content_height = content_height;
        self.page_height = page_height;
        self.offset = self.offset.min(self.max_offset());
    }

    pub(crate) fn scroll_up(&mut self) {
        self.offset = self.offset.saturating_sub(1);
    }

    pub(crate) fn scroll_down(&mut self) {
        self.offset = self.offset.saturating_add(1).min(self.max_offset());
    }

    pub(crate) fn scroll_page_up(&mut self) {
        self.offset = self
            .offset
            .saturating_add(1)
            .saturating_sub(self.page_height.max(1));
    }

    pub(crate) fn scroll_page_down(&mut self) {
        self.offset = self
            .offset
            .saturating_add(self.page_height.max(1))
            .saturating_sub(1)
            .min(self.max_offset());
    }

    pub(crate) fn scroll_to_top(&mut self) {
        self.offset = 0;
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        self.offset = self.max_offset();
    }

    pub(crate) fn set_offset(&mut self, offset: u16) {
        self.offset = offset.min(self.max_offset());
    }

    pub(crate) fn is_at_bottom(&self) -> bool {
        self.offset >= self.max_offset()
    }

    fn max_offset(&self) -> u16 {
        self.content_height.saturating_sub(self.page_height)
    }
}

#[derive(Debug, Clone, Copy)]
struct ScrollbarDrag {
    grab_offset: u16,
}

#[derive(Debug)]
pub struct ConversationPanel {
    pub(crate) tasks: crate::tasks::TaskManager,
    /// The UI-free conversation model: history items and turn-usage counter.
    /// The panel adds the view state below on top of it. Shared with the
    /// runner task that drives the turn — the runner appends under brief locks
    /// from its background task while the panel renders it every frame, so
    /// every access here locks briefly and never holds the guard across an
    /// await (there are none in the UI thread) or a render sub-call.
    pub(crate) conversation: std::sync::Arc<std::sync::Mutex<crate::conversation::Conversation>>,
    pub(crate) scroll_view_state: ConversationScrollState,
    pub pending_message: Option<String>,
    pub receiving_response: Option<PartialResponse>,
    /// The current active work phase of the turn. Replaces the old cluster of
    /// mutually-exclusive `tool_running`/`creating_tool_call`/… booleans:
    /// exactly one phase is active at a time, so a single enum models it
    /// without invalid combinations. "Thinking" is not a phase — it is derived
    /// from [`ActivePhase::None`] while a response is still streaming.
    pub phase: ActivePhase,
    /// When true the view follows new content at the bottom. Scrolling up turns
    /// it off; scrolling back to the bottom turns it on again. This replaces
    /// re-snapping on every chunk, which fought manual scrolling during streaming.
    pub(crate) stick_to_bottom: bool,
    /// Timestamp of the last mouse-wheel scroll, for scroll acceleration.
    last_scroll_at: Option<std::time::Instant>,
    /// Timestamp of the last scroll activity of any kind (wheel, keys, jump to
    /// bottom). Drives the auto-hiding scrollbar: the thumb is only painted
    /// for a short window after this.
    pub(crate) last_scroll_activity_at: Option<std::time::Instant>,
    /// Indices into `items` that the user has expanded. Foldable items (reasoning,
    /// tool calls, tool results) render collapsed unless their index is here.
    pub(crate) expanded_items: HashSet<usize>,
    /// View-only override; individual expansion choices remain intact.
    pub(crate) expand_all: bool,
    /// Stable first-call ids of tool groups the user opened.
    pub(crate) expanded_tool_groups: HashSet<String>,
    /// Shared across live/committed views: a stable group key inherits member
    /// expansion only once, even after a manual collapse or a commit.
    pub(crate) seen_tool_groups: HashSet<String>,
    /// The screen area the panel last rendered into, and the scroll offset used,
    /// so a mouse click can be mapped back to the item under the cursor.
    view_area: Rect,
    view_offset: u16,
    /// Screen area of the "jump to bottom" indicator from the last render, when
    /// the view is scrolled up. `None` when at the bottom (indicator hidden).
    jump_button: Option<Rect>,
    /// Per-item vertical extent in scroll-buffer coordinates: `(index, top, bottom)`.
    /// Recorded each render and consulted on click.
    pub(crate) item_layout: Vec<(usize, u16, u16)>,
    /// Group header/member hit regions from the last render. Kept separate
    /// from `item_layout`, which remains one entry per cached paragraph for
    /// selection extraction.
    pub(crate) tool_group_layout: Vec<ToolGroupLayout>,
    /// Live (streaming) group hit regions from the last render, checked before
    /// `live_item_layout` so a click on a member row toggles that member
    /// instead of the group paragraph's slot.
    live_tool_group_layout: Vec<ToolGroupLayout>,
    /// Per-live-item vertical extent: `(live_index, top, bottom)`. Recorded
    /// alongside `item_layout` so clicks on streaming items can be mapped.
    live_item_layout: Vec<(usize, u16, u16)>,
    pub(crate) render_cache: RenderCache,
    pub(crate) image_previews: Arc<crate::ui::image_preview::ImagePreviewStore>,
    pub(crate) viewport_paragraph_cache: ViewportParagraphCache,
    /// Monotonic frame counter, incremented every render. Drives the animated
    /// "Thinking..." dots on the live reasoning indicator during streaming.
    pub(crate) frame_count: u64,
    /// Indices into the live (streaming) items that the user has expanded.
    /// Cleared when a new stream starts.
    pub(crate) live_expanded_items: HashSet<usize>,
    /// Group keys of live (streaming) tool groups the user has expanded.
    /// Mirrors [`Self::expanded_tool_groups`] for the in-flight view; live
    /// groups stay collapsed by default.
    pub(crate) live_expanded_groups: HashSet<String>,
    /// The current mouse text selection, if any.
    pub(crate) selection: Option<Selection>,
    /// Latest screen cell reported while the left button is held. Keeping it
    /// after the pointer reaches an edge lets timer ticks continue auto-scroll
    /// even though terminals only emit another drag event when the mouse moves.
    selection_drag_position: Option<(u16, u16)>,
    pressed_link: Option<String>,
    pressed_image: Option<usize>,
    image_placements: Vec<crate::ui::image_preview::ImagePlacement>,
    copied_at: Option<std::time::Instant>,
    pointer_position: Option<(u16, u16)>,
    pointer_pressed: Option<ConversationPointerTarget>,
    pointer_animation: crate::ui::interaction::InteractionAnimation,
    /// The streaming items' paragraphs from the last render (paragraph, height,
    /// copy buttons). Exploring-group entries are moved forward unchanged on a
    /// cache hit; all entries are also kept for selection and copy-button clicks.
    pub(crate) live_paragraphs: Vec<LiveParagraph>,
    /// Group header hit regions parallel to `live_paragraphs`. Keeping these
    /// with the cached paragraph avoids rebuilding click geometry on cache hits.
    pub(crate) live_group_headers: Vec<LiveGroupHeader>,
    /// Present when the live snapshot contains only cacheable items (Exploring
    /// groups and/or Markdown items). Dynamic tool-call output deliberately
    /// bypasses this cache.
    pub(crate) live_render_cache: Option<LiveRenderCache>,
    /// Background renderer for ordinary in-flight assistant Markdown. The
    /// worker is lazy so idle panels do not create a thread.
    pub(crate) live_markdown_worker: Option<LiveMarkdownWorker>,
    /// Front-buffer candidates keyed by the API output message id. A frame may
    /// continue painting the previous candidate while a newer revision is
    /// being generated off-thread.
    pub(crate) live_markdown_front: HashMap<String, LiveMarkdownSnapshot>,
    /// Generation is bumped whenever a response is started/committed/aborted;
    /// results from an older response are then harmlessly discarded.
    pub(crate) live_markdown_generation: u64,
    /// Width for which the current live Markdown job/front buffer was built.
    pub(crate) live_markdown_width: u16,
    /// Last submitted `(generation, item_revision, width, expanded)` per item,
    /// used to avoid resubmitting the same snapshot on every frame.
    pub(crate) live_markdown_last_job: HashMap<String, (u64, u64, u16, bool)>,
    /// A completed Markdown item can remain in `PartialResponse` while a tool
    /// call streams afterward. Submit that finished item once, then leave it
    /// alone until its item revision, width, or expansion state changes.
    pub(crate) live_markdown_finished_job: HashMap<String, (u64, u16, bool)>,
    /// Newly committed items whose live front-buffer key can still receive a
    /// background result. The value is the live key; the key in this map is
    /// the item's absolute conversation index, which remains stable after the
    /// response is appended.
    pub(crate) live_markdown_history_keys: HashMap<usize, String>,
    /// Last `(width, expanded)` request submitted for a committed hand-off
    /// item, preventing a history frame from cloning it repeatedly while the
    /// worker is still rendering.
    pub(crate) live_markdown_history_last_job: HashMap<usize, (u16, bool)>,
    /// History entries that need rebuilding after a worker result arrives.
    /// Keeping this separate from `RenderCache` preserves unrelated old
    /// Markdown paragraphs across the asynchronous hand-off.
    pub(crate) live_markdown_history_dirty: HashSet<usize>,
    /// Final per-item revisions captured at commit, used to ensure an older
    /// front snapshot is not mistaken for the completed response.
    pub(crate) live_markdown_history_revisions: HashMap<usize, u64>,
    #[cfg(test)]
    pub(crate) live_explore_builds: u64,
    #[cfg(test)]
    pub(crate) live_explore_cache_hits: u64,
    /// Vertical extent `(top, height)` of the pending-message note in the last
    /// render, for selection extraction.
    pub(crate) pending_layout: Option<(u16, u16)>,
    /// Total content height from the previous render. Used to detect new
    /// content arriving while the user is scrolled up (which counts as scroll
    /// activity for the auto-hiding scrollbar).
    pub(crate) last_content_height: u16,
    /// Screen-space scrollbar geometry from the most recent frame. Geometry is
    /// retained while the thumb is auto-hidden so moving onto its track can
    /// reveal and drag it without first using the wheel.
    scrollbar_track: Option<Rect>,
    scrollbar_thumb: Option<Rect>,
    scrollbar_drag: Option<ScrollbarDrag>,
}

impl ConversationPanel {
    pub(crate) fn toggle_expand_all(&mut self) {
        self.expand_all = !self.expand_all;
        self.live_render_cache = None;
        self.viewport_paragraph_cache = ViewportParagraphCache::default();
    }

    pub fn new() -> Self {
        Self::from_shared(std::sync::Arc::new(std::sync::Mutex::new(
            crate::conversation::Conversation::new(),
        )))
    }

    pub(crate) fn from_shared(
        conversation: std::sync::Arc<std::sync::Mutex<crate::conversation::Conversation>>,
    ) -> Self {
        ConversationPanel {
            tasks: crate::tasks::TaskManager::default(),
            conversation,
            scroll_view_state: ConversationScrollState::default(),
            pending_message: None,
            receiving_response: None,
            phase: ActivePhase::None,
            stick_to_bottom: true,
            last_scroll_at: None,
            last_scroll_activity_at: None,
            expanded_items: HashSet::new(),
            expand_all: false,
            expanded_tool_groups: HashSet::new(),
            seen_tool_groups: HashSet::new(),
            view_area: Rect::ZERO,
            view_offset: 0,
            jump_button: None,
            item_layout: Vec::new(),
            tool_group_layout: Vec::new(),
            live_item_layout: Vec::new(),
            live_tool_group_layout: Vec::new(),
            render_cache: RenderCache::default(),
            image_previews: Arc::new(crate::ui::image_preview::ImagePreviewStore::default()),
            viewport_paragraph_cache: ViewportParagraphCache::default(),
            frame_count: 0,
            live_expanded_items: HashSet::new(),
            live_expanded_groups: HashSet::new(),
            selection: None,
            selection_drag_position: None,
            pressed_link: None,
            pressed_image: None,
            image_placements: Vec::new(),
            copied_at: None,
            pointer_position: None,
            pointer_pressed: None,
            pointer_animation: crate::ui::interaction::InteractionAnimation::default(),
            live_paragraphs: Vec::new(),
            live_group_headers: Vec::new(),
            live_render_cache: None,
            live_markdown_worker: None,
            live_markdown_front: HashMap::new(),
            live_markdown_generation: 0,
            live_markdown_width: 0,
            live_markdown_last_job: HashMap::new(),
            live_markdown_finished_job: HashMap::new(),
            live_markdown_history_keys: HashMap::new(),
            live_markdown_history_last_job: HashMap::new(),
            live_markdown_history_dirty: HashSet::new(),
            live_markdown_history_revisions: HashMap::new(),
            #[cfg(test)]
            live_explore_builds: 0,
            #[cfg(test)]
            live_explore_cache_hits: 0,
            pending_layout: None,
            last_content_height: 0,
            scrollbar_track: None,
            scrollbar_thumb: None,
            scrollbar_drag: None,
        }
    }

    /// Records the layout from the last render so clicks can be mapped to items.
    pub(crate) fn set_layout(
        &mut self,
        area: Rect,
        offset: u16,
        item_layout: Vec<(usize, u16, u16)>,
        live_item_layout: Vec<(usize, u16, u16)>,
        tool_group_layout: Vec<ToolGroupLayout>,
        live_tool_group_layout: Vec<ToolGroupLayout>,
    ) {
        self.view_area = area;
        self.view_offset = offset;
        self.item_layout = item_layout;
        self.live_item_layout = live_item_layout;
        self.tool_group_layout = tool_group_layout;
        self.live_tool_group_layout = live_tool_group_layout;
    }

    pub(crate) fn set_image_placements(
        &mut self,
        placements: Vec<crate::ui::image_preview::ImagePlacement>,
    ) {
        self.image_placements = placements;
    }

    /// Drop the marker registry and every pointer artifact that refers to its
    /// numeric image ids. These must move together because a fresh registry
    /// starts allocating ids from zero again.
    pub(crate) fn invalidate_image_previews(&mut self) {
        self.image_previews.clear();
        self.viewport_paragraph_cache = ViewportParagraphCache::default();
        self.image_placements.clear();
        // Paragraph markers, hit regions, and the semantic target captured on
        // mouse-down are one generation. If any side is rebuilt, cancel the
        // whole gesture rather than letting mouse-up activate reused ids.
        self.selection = None;
        self.selection_drag_position = None;
        self.pressed_link = None;
        self.pressed_image = None;
        self.pointer_pressed = None;
        self.pointer_animation.cancel();
    }

    pub(crate) fn image_viewer(
        &self,
        image_id: usize,
    ) -> Option<crate::ui::image_preview::ImageViewer> {
        self.image_previews.viewer(image_id)
    }

    pub(crate) fn update_scrollbar_geometry(&mut self, track: Rect) {
        if track.width == 0
            || track.height == 0
            || self.scroll_view_state.content_height <= self.scroll_view_state.page_height
        {
            self.scrollbar_track = None;
            self.scrollbar_thumb = None;
            self.scrollbar_drag = None;
            return;
        }
        let page = u32::from(self.scroll_view_state.page_height);
        let content = u32::from(self.scroll_view_state.content_height);
        let thumb_height = ((u32::from(track.height) * page) / content)
            .max(1)
            .min(u32::from(track.height)) as u16;
        let travel = track.height.saturating_sub(thumb_height);
        let max_offset = self.scroll_view_state.max_offset();
        let thumb_top = if max_offset == 0 {
            0
        } else {
            (u32::from(travel) * u32::from(self.scroll_view_state.offset) / u32::from(max_offset))
                as u16
        };
        self.scrollbar_track = Some(track);
        self.scrollbar_thumb = Some(Rect::new(
            track.x,
            track.y.saturating_add(thumb_top),
            track.width,
            thumb_height,
        ));
    }

    pub(crate) fn scrollbar_thumb(&self) -> Option<Rect> {
        self.scrollbar_thumb
    }

    pub(crate) fn scrollbar_hovered(&self) -> bool {
        self.pointer_position
            .is_some_and(|(column, row)| self.scrollbar_hit(column, row))
    }

    pub(crate) fn scrollbar_pressed(&self) -> bool {
        self.scrollbar_hovered()
            && self.pointer_pressed == Some(ConversationPointerTarget::Scrollbar)
    }

    fn scrollbar_hit(&self, column: u16, row: u16) -> bool {
        self.scrollbar_track
            .is_some_and(|track| track.contains((column, row).into()))
    }

    pub(crate) fn begin_scrollbar_drag(&mut self, column: u16, row: u16) -> bool {
        let (Some(track), Some(thumb)) = (self.scrollbar_track, self.scrollbar_thumb) else {
            return false;
        };
        if !track.contains((column, row).into()) {
            return false;
        }
        let grab_offset = if thumb.contains((column, row).into()) {
            row.saturating_sub(thumb.y)
        } else {
            thumb.height / 2
        };
        self.scrollbar_drag = Some(ScrollbarDrag { grab_offset });
        self.drag_scrollbar(row);
        true
    }

    pub(crate) fn drag_scrollbar(&mut self, row: u16) -> bool {
        let (Some(drag), Some(track), Some(thumb)) = (
            self.scrollbar_drag,
            self.scrollbar_track,
            self.scrollbar_thumb,
        ) else {
            return false;
        };
        let travel = track.height.saturating_sub(thumb.height);
        let desired_top = row
            .saturating_sub(track.y)
            .saturating_sub(drag.grab_offset)
            .min(travel);
        let max_offset = self.scroll_view_state.max_offset();
        let offset = if travel == 0 {
            0
        } else {
            ((u32::from(desired_top) * u32::from(max_offset) + u32::from(travel / 2))
                / u32::from(travel)) as u16
        };
        self.scroll_view_state.set_offset(offset);
        self.stick_to_bottom = self.scroll_view_state.is_at_bottom();
        self.note_scroll_activity();
        self.update_scrollbar_geometry(track);
        true
    }

    pub(crate) fn end_scrollbar_drag(&mut self) -> bool {
        self.scrollbar_drag.take().is_some()
    }

    pub(crate) fn scrollbar_dragging(&self) -> bool {
        self.scrollbar_drag.is_some()
    }

    fn image_at_screen(&self, column: u16, row: u16) -> Option<usize> {
        self.image_placements
            .iter()
            .find(|placement| placement.area.contains((column, row).into()))
            .map(|placement| placement.image_id)
    }

    pub(super) fn screen_cell_is_image(&self, column: u16, row: u16) -> bool {
        self.image_at_screen(column, row).is_some()
    }

    fn pointer_hit_buffer(&self, x: u16, y: u16) -> Option<ConversationPointerHit> {
        if let Some(placement) = self.image_placements.iter().find(|placement| {
            let relative_x = placement.area.x.saturating_sub(self.view_area.x);
            let buffer_y = placement
                .area
                .y
                .saturating_sub(self.view_area.y)
                .saturating_add(self.view_offset);
            x >= relative_x
                && x < relative_x.saturating_add(placement.area.width)
                && y >= buffer_y
                && y < buffer_y.saturating_add(placement.area.height)
        }) {
            let relative_x = placement.area.x.saturating_sub(self.view_area.x);
            let buffer_y = placement
                .area
                .y
                .saturating_sub(self.view_area.y)
                .saturating_add(self.view_offset);
            return Some(ConversationPointerHit {
                target: ConversationPointerTarget::Image {
                    image_id: placement.image_id,
                },
                rect: Rect::new(
                    relative_x,
                    buffer_y,
                    placement.area.width,
                    placement.area.height,
                ),
            });
        }
        if let Some(url) = self.link_at(x, y) {
            let hash = blake3::hash(url.as_bytes());
            let bytes = hash.as_bytes();
            let fingerprint = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            return Some(ConversationPointerHit {
                target: ConversationPointerTarget::Link { fingerprint },
                rect: Rect::new(x, y, 1, 1),
            });
        }
        let live_item = self
            .live_item_layout
            .iter()
            .find(|&&(_, top, bottom)| y >= top && y < bottom)
            .copied();
        // Controls embedded in a card take priority over both its nested member
        // and its outer group. The target rectangle stays limited to the label.
        if let Some((index, top, _)) = live_item
            && let Some((start, end)) =
                self.live_paragraphs
                    .get(index)
                    .and_then(|(paragraph, _, buttons)| {
                        paragraph.copy_button_bounds(buttons, y - top, x)
                    })
        {
            return Some(ConversationPointerHit {
                target: ConversationPointerTarget::LiveCopyButton { index },
                rect: Rect::new(start, y, end.saturating_sub(start), 1),
            });
        }

        for (layout, group) in self.live_tool_group_layout.iter().enumerate() {
            if let Some((member, header)) = group
                .member_headers
                .iter()
                .enumerate()
                .find(|(_, header)| x >= MEMBER_INDENT && y >= header.top && y < header.bottom)
            {
                return Some(ConversationPointerHit {
                    target: ConversationPointerTarget::GroupMember {
                        live: true,
                        layout,
                        member,
                    },
                    rect: Rect::new(
                        MEMBER_INDENT,
                        header.top,
                        self.view_area.width.saturating_sub(MEMBER_INDENT),
                        header.bottom - header.top,
                    ),
                });
            }
            if y >= group.top && y < group.bottom {
                return Some(ConversationPointerHit {
                    target: ConversationPointerTarget::GroupHeader { live: true, layout },
                    rect: Rect::new(0, group.top, self.view_area.width, group.bottom - group.top),
                });
            }
        }

        if let Some((index, top, bottom)) = live_item {
            let foldable = self.receiving_response.as_ref().is_some_and(|response| {
                response
                    .message_item_refs()
                    .get(index)
                    .is_some_and(|(item, _)| {
                        matches!(item, OutputItem::Reasoning(_) | OutputItem::FunctionCall(_))
                    })
            });
            if foldable {
                return Some(ConversationPointerHit {
                    target: ConversationPointerTarget::LiveItem { index },
                    rect: Rect::new(0, top, self.view_area.width, bottom - top),
                });
            }
        }

        let history_item = self
            .item_layout
            .iter()
            .find(|&&(_, top, bottom)| y >= top && y < bottom)
            .copied();
        if let Some((index, top, _)) = history_item
            && let Some(entry) = self.render_cache.entries.get(index)
            && let Some((start, end)) =
                entry
                    .paragraph
                    .copy_button_bounds(&entry.copy_buttons, y - top, x)
        {
            return Some(ConversationPointerHit {
                target: ConversationPointerTarget::HistoryCopyButton { index },
                rect: Rect::new(start, y, end.saturating_sub(start), 1),
            });
        }

        for (layout, group) in self.tool_group_layout.iter().enumerate() {
            if let Some((member, header)) = group
                .member_headers
                .iter()
                .enumerate()
                .find(|(_, header)| x >= MEMBER_INDENT && y >= header.top && y < header.bottom)
            {
                return Some(ConversationPointerHit {
                    target: ConversationPointerTarget::GroupMember {
                        live: false,
                        layout,
                        member,
                    },
                    rect: Rect::new(
                        MEMBER_INDENT,
                        header.top,
                        self.view_area.width.saturating_sub(MEMBER_INDENT),
                        header.bottom - header.top,
                    ),
                });
            }
            if y >= group.top && y < group.bottom {
                return Some(ConversationPointerHit {
                    target: ConversationPointerTarget::GroupHeader {
                        live: false,
                        layout,
                    },
                    rect: Rect::new(0, group.top, self.view_area.width, group.bottom - group.top),
                });
            }
        }

        if let Some((index, top, bottom)) = history_item
            && self
                .render_cache
                .entries
                .get(index)
                .is_some_and(|entry| entry.foldable)
        {
            return Some(ConversationPointerHit {
                target: ConversationPointerTarget::HistoryItem { index },
                rect: Rect::new(0, top, self.view_area.width, bottom - top),
            });
        }
        None
    }

    pub(crate) fn pointer_hit_screen(
        &self,
        column: u16,
        row: u16,
    ) -> Option<ConversationPointerHit> {
        let (x, y) = self.to_buffer_pos(column, row, false)?;
        self.pointer_hit_buffer(x, y)
    }

    pub(crate) fn pointer_hit(&self) -> Option<ConversationPointerHit> {
        let (column, row) = self.pointer_position?;
        self.pointer_hit_screen(column, row)
    }

    fn pointer_target_screen(&self, column: u16, row: u16) -> Option<ConversationPointerTarget> {
        if self.jump_button_hit(column, row) {
            Some(ConversationPointerTarget::JumpButton)
        } else if self.scrollbar_hit(column, row) {
            Some(ConversationPointerTarget::Scrollbar)
        } else {
            self.pointer_hit_screen(column, row).map(|hit| hit.target)
        }
    }

    fn pointer_target(&self) -> Option<ConversationPointerTarget> {
        let (column, row) = self.pointer_position?;
        self.pointer_target_screen(column, row)
    }

    pub(crate) fn hovered_image_id(&self) -> Option<usize> {
        let (column, row) = self.pointer_position?;
        self.image_at_screen(column, row)
    }

    pub(crate) fn pointer_is_pressed(&self, target: ConversationPointerTarget) -> bool {
        self.pointer_pressed == Some(target)
    }

    pub(crate) fn pointer_moved(&mut self, column: u16, row: u16) {
        let previous = self.pointer_target();
        let next = self.pointer_target_screen(column, row);
        self.pointer_position = Some((column, row));
        if previous != next {
            if next.is_some_and(|target| !matches!(target, ConversationPointerTarget::Image { .. }))
            {
                self.pointer_animation.restart();
            } else {
                // Protocol-rendered image cells encode their pixels in the
                // foreground/background colors. A card-style hover fill would
                // visibly corrupt the image, so images keep their native cells.
                self.pointer_animation.cancel();
            }
        }
    }

    pub(crate) fn pointer_down(&mut self, column: u16, row: u16) {
        self.pointer_moved(column, row);
        self.pointer_pressed = self.pointer_target_screen(column, row);
        if self.pointer_pressed.is_some() {
            self.pointer_animation.cancel();
        }
    }

    pub(crate) fn pointer_dragged(&mut self, column: u16, row: u16) {
        // Terminals re-report a held press on the same cell (touchpad jitter,
        // button-event tracking). That is not movement: keep the press alive
        // so release still activates what was pressed.
        if self.pointer_position == Some((column, row)) {
            return;
        }
        self.pointer_moved(column, row);
        self.pointer_pressed = None;
    }

    pub(crate) fn pointer_up(&mut self, column: u16, row: u16) {
        self.pointer_moved(column, row);
        self.pointer_pressed = None;
    }

    pub(crate) fn clear_pointer_feedback(&mut self) {
        self.pointer_position = None;
        self.pointer_pressed = None;
        self.pointer_animation.cancel();
    }

    pub(crate) fn pointer_hover_background(&self) -> ratatui::style::Color {
        self.pointer_animation.hover_background()
    }

    pub(crate) fn interaction_animation_active(&self) -> bool {
        self.pointer_animation.active()
    }

    /// Handles a left click at the given screen coordinates: if it lands on a
    /// foldable item (finished or live), toggle that item's expanded state.
    pub fn handle_click(&mut self, column: u16, row: u16) -> Result<(), &'static str> {
        if let Some((x_rel, buffer_y)) = self.to_buffer_pos(column, row, false) {
            return self.handle_buffer_click(x_rel, buffer_y);
        }
        Ok(())
    }

    /// Resolves usage and recalled-memory clicks without changing disclosure state.
    pub(crate) fn details_turn_at_buffer(&self, column: u16, row: u16) -> Option<usize> {
        let &(index, top, _) = self
            .item_layout
            .iter()
            .find(|&&(_, top, bottom)| row >= top && row < bottom)?;
        if self.render_cache.entries.get(index).is_some_and(|entry| {
            entry
                .paragraph
                .copy_button(&entry.copy_buttons, row - top, column)
                .is_some()
        }) {
            return None;
        }
        let conversation = self.conversation.try_lock().ok()?;
        let shows_details = match conversation.items.get(index)? {
            MessageItem::Usage(..) => true,
            MessageItem::Input(input) => {
                crate::ui::components::messages::recall_message::RecallMessage::from_input(input)
                    .is_some()
            }
            _ => false,
        };
        if !shows_details {
            return None;
        }
        crate::ui::components::sidebar::turns::turn_index_for_entry(&conversation.items, index)
    }

    /// Handles a click already mapped into scroll-buffer coordinates. Mouse
    /// releases use the position captured on button-down so a render between
    /// down and up cannot redirect the click to a different item.
    pub fn handle_buffer_click(&mut self, x_rel: u16, buffer_y: u16) -> Result<(), &'static str> {
        // Controls embedded in a live card win over both nested and outer-card
        // disclosure. This includes copy buttons inside grouped reasoning.
        let live_item = self
            .live_item_layout
            .iter()
            .find(|&&(_, top, bottom)| buffer_y >= top && buffer_y < bottom)
            .copied();
        if let Some((live_idx, top, _)) = live_item
            && let Some(content) =
                self.live_paragraphs
                    .get(live_idx)
                    .and_then(|(paragraph, _, buttons)| {
                        paragraph.copy_button(buttons, buffer_y - top, x_rel)
                    })
        {
            return self.copy_code_block(&content);
        }

        // Live groups own their complete card. Nested members take priority
        // inside the indented child column; every other point toggles the
        // outer group. A drag never reaches this click path, so details remain
        // selectable even though stationary clicks fold the card.
        if let Some(group) = self
            .live_tool_group_layout
            .iter()
            .find(|group| buffer_y >= group.top && buffer_y < group.bottom)
        {
            if let Some(header) = group.member_headers.iter().find(|header| {
                x_rel >= MEMBER_INDENT && buffer_y >= header.top && buffer_y < header.bottom
            }) {
                let index = header.index;
                if let Some(base) = group.live_index_base
                    && index >= base
                {
                    let live_index = index - base;
                    if !self.live_expanded_items.remove(&live_index) {
                        self.live_expanded_items.insert(live_index);
                    }
                } else if !self.expanded_items.remove(&index) {
                    self.expanded_items.insert(index);
                }
            } else {
                let key = group.key.clone();
                if !self.live_expanded_groups.remove(&key)
                    && !self.expanded_tool_groups.remove(&key)
                {
                    self.live_expanded_groups.insert(key);
                }
            }
            return Ok(());
        }

        // Live items sit after finished items in the scroll buffer; check them
        // first so they take priority when layout ranges overlap (they shouldn't,
        // but this is the safer ordering).
        if let Some((live_idx, _, _)) = live_item {
            let foldable = self.receiving_response.as_ref().is_some_and(|response| {
                response
                    .message_item_refs()
                    .get(live_idx)
                    .is_some_and(|(item, _)| {
                        matches!(item, OutputItem::Reasoning(_) | OutputItem::FunctionCall(_))
                    })
            });
            if foldable && !self.live_expanded_items.remove(&live_idx) {
                self.live_expanded_items.insert(live_idx);
            }
            return Ok(());
        }

        let history_item = self
            .item_layout
            .iter()
            .find(|&&(_, top, bottom)| buffer_y >= top && buffer_y < bottom)
            .copied();
        if let Some((index, top, _)) = history_item
            && let Some(content) = self.render_cache.entries.get(index).and_then(|entry| {
                entry
                    .paragraph
                    .copy_button(&entry.copy_buttons, buffer_y - top, x_rel)
            })
        {
            return self.copy_code_block(&content);
        }

        // A grouped entry owns its full extent. Indented child cards take
        // priority; the remaining area toggles the outer card.
        if let Some(group) = self
            .tool_group_layout
            .iter()
            .find(|group| buffer_y >= group.top && buffer_y < group.bottom)
        {
            if let Some(header) = group.member_headers.iter().find(|header| {
                x_rel >= MEMBER_INDENT && buffer_y >= header.top && buffer_y < header.bottom
            }) {
                let index = header.index;
                if !self.expanded_items.remove(&index) {
                    self.expanded_items.insert(index);
                }
            } else {
                let key = group.key.clone();
                if !self.expanded_tool_groups.remove(&key) {
                    self.expanded_tool_groups.insert(key);
                }
            }
            return Ok(());
        }

        if let Some((index, _, _)) = history_item
            && self
                .render_cache
                .entries
                .get(index)
                .is_some_and(|entry| entry.foldable)
            && !self.expanded_items.remove(&index)
        {
            self.expanded_items.insert(index);
        }
        Ok(())
    }

    /// Copies a code block's content to the clipboard, reporting failure.
    fn copy_code_block(&mut self, content: &str) -> Result<(), &'static str> {
        if !crate::clipboard::copy(content) {
            return Err("failed to copy code block to clipboard");
        }
        self.show_copied();
        Ok(())
    }

    pub(crate) fn show_copied(&mut self) {
        self.copied_at = Some(std::time::Instant::now());
    }

    pub(crate) fn copied_visible(&self) -> bool {
        self.copied_at
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(1500))
    }

    /// Maps screen coordinates into scroll-buffer coordinates, clamping into
    /// the panel area. Returns `None` when the point is outside the panel.
    fn to_buffer_pos(&self, column: u16, row: u16, clamp: bool) -> Option<(u16, u16)> {
        let area = self.view_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let (column, row) = if clamp {
            (
                column.clamp(area.x, area.right() - 1),
                row.clamp(area.y, area.bottom() - 1),
            )
        } else {
            if column < area.x || column >= area.right() || row < area.y || row >= area.bottom() {
                return None;
            }
            (column, row)
        };
        Some((
            column - area.x,
            (row - area.y).saturating_add(self.view_offset),
        ))
    }

    /// Resolve against the cached, unthemed paragraph, not the screen buffer.
    /// This preserves wrap geometry even when the first link row is scrolled off
    /// screen. Supports the welcome project URL and assistant Markdown messages.
    fn link_at(&self, x: u16, y: u16) -> Option<String> {
        let welcome = WelcomeMessage;
        if y < welcome.line_count(self.render_cache.width) {
            return welcome
                .link_at(self.render_cache.width, x, y)
                .map(str::to_owned);
        }
        let history = self
            .item_layout
            .iter()
            .find(|(_, top, bottom)| y >= *top && y < *bottom);
        let (paragraph, height, top, source) = if let Some(&(index, top, bottom)) = history {
            let entry = self.render_cache.entries.get(index)?;
            if entry.lazy || entry.hidden || entry.tool_group.is_some() {
                return None;
            }
            // Pointer hover must never stall a frame behind the runner (or
            // deadlock if a future render path accidentally retains its frame
            // snapshot). A skipped hover can be recomputed on the next frame.
            let conversation = self.conversation.try_lock().ok()?;
            let MessageItem::Output(OutputItem::Message(message)) =
                conversation.items.get(index)?
            else {
                return None;
            };
            (
                &entry.paragraph,
                bottom - top,
                top,
                crate::ui::components::messages::assistant::text::markdown_source(message),
            )
        } else {
            let &(index, top, bottom) = self
                .live_item_layout
                .iter()
                .find(|(_, top, bottom)| y >= *top && y < *bottom)?;
            if self.live_group_headers.get(index)?.is_some() {
                return None;
            }
            let items = self.receiving_response.as_ref()?.message_item_refs();
            let (OutputItem::Message(message), _) = items.get(index)? else {
                return None;
            };
            (
                &self.live_paragraphs.get(index)?.0,
                bottom - top,
                top,
                crate::ui::components::messages::assistant::text::markdown_source(message),
            )
        };
        if !source.contains("](") {
            return None;
        }
        let width = self.render_cache.width;
        // Bound click-time allocation; enormous messages remain selectable.
        if usize::from(width) * usize::from(height) > 1_000_000 {
            return None;
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        match paragraph {
            LiveParagraphContent::Paragraph(paragraph) => {
                paragraph.as_ref().render(buffer.area, &mut buffer)
            }
            LiveParagraphContent::Incremental(paragraph) => {
                paragraph.render(buffer.area, &mut buffer, 0)
            }
        }
        super::links::hit(&source, &buffer, x, y - top)
    }

    /// Left button pressed: start a potential selection at this point.
    pub fn selection_begin(&mut self, column: u16, row: u16) {
        self.selection_drag_position = None;
        self.pressed_image = self.image_at_screen(column, row);
        self.pressed_link = self
            .pressed_image
            .is_none()
            .then(|| self.to_buffer_pos(column, row, false))
            .flatten()
            .and_then(|(x, y)| self.link_at(x, y));
        self.selection = self.to_buffer_pos(column, row, false).map(|pos| Selection {
            anchor: pos,
            head: pos,
            screen_anchor: (column, row),
            dragging: false,
        });
    }

    /// Cancel an in-progress pointer gesture without preserving a partial selection.
    pub(crate) fn cancel_pointer_gesture(&mut self) {
        self.selection = None;
        self.selection_drag_position = None;
        self.pressed_link = None;
        self.pressed_image = None;
        self.scrollbar_drag = None;
        self.clear_pointer_feedback();
    }

    /// Mouse dragged with the left button held: extend the selection.
    pub fn selection_drag(&mut self, column: u16, row: u16) {
        // Same rule as `pointer_dragged`: a drag report on the pressed cell is
        // not a selection. Otherwise a stationary click would finish as
        // `Copied` instead of activating the target under the cursor. Once a
        // drag has started, returning to the anchor must still move the head.
        if self.selection.as_ref().is_some_and(|selection| {
            !selection.dragging && selection.screen_anchor == (column, row)
        }) {
            return;
        }
        self.pressed_link = None;
        self.pressed_image = None;
        if let Some(selection) = self.selection.as_mut() {
            selection.dragging = true;
        }
        self.selection_drag_position = self.selection.as_ref().map(|_| (column, row));
        // Auto-scroll when dragging against the top/bottom edge so the
        // selection can extend past the visible window. The terminal clamps the
        // mouse row to its bounds, so a drag beyond the edge keeps arriving at
        // the edge row — treat that as "scroll and keep selecting". Selection
        // coordinates are absolute (buffer) positions, so scrolling moves the
        // window while the anchor stays put and the head reaches new content.
        let area = self.view_area;
        if self.selection.is_some() && area.height > 0 {
            if row >= area.bottom().saturating_sub(1) {
                self.scroll_down_by(1);
            } else if row <= area.y {
                self.scroll_up_by(1);
            }
        }
        let Some(pos) = self.to_buffer_pos(column, row, true) else {
            return;
        };
        if let Some(sel) = self.selection.as_mut() {
            if pos != sel.anchor {
                sel.dragging = true;
            }
            sel.head = pos;
        }
    }

    /// Whether a held selection is resting against a vertical viewport edge.
    pub(crate) fn selection_auto_scroll_active(&self) -> bool {
        let Some((_, row)) = self.selection_drag_position else {
            return false;
        };
        let area = self.view_area;
        self.selection.is_some()
            && area.height > 0
            && (row <= area.y || row >= area.bottom().saturating_sub(1))
    }

    /// Continue an edge drag from a timer tick without requiring mouse motion.
    pub(crate) fn selection_auto_scroll_tick(&mut self) {
        if !self.selection_auto_scroll_active() {
            return;
        }
        if let Some((column, row)) = self.selection_drag_position {
            self.selection_drag(column, row);
        }
    }

    /// Left button released: either finish a drag selection (returning the
    /// selected text) or report a plain click.
    pub fn selection_end(&mut self, column: u16, row: u16) -> SelectionEnd {
        // Streaming can change `view_offset` between Down and Up. Compare the
        // physical screen cell first so a stationary title click is not
        // mistaken for a buffer-coordinate drag after the layout moves.
        if let Some(sel) = self
            .selection
            .filter(|sel| !sel.dragging && sel.screen_anchor == (column, row))
        {
            // Validate against the original buffer coordinate, not whatever a
            // redraw placed under the physical cursor. This preserves harmless
            // viewport movement while preventing a replaced target from being
            // activated with stale mouse-down state.
            let pressed_target = self.pointer_pressed;
            let current_target = self
                .pointer_hit_buffer(sel.anchor.0, sel.anchor.1)
                .map(|hit| hit.target);
            self.selection = None;
            self.selection_drag_position = None;
            if pressed_target != current_target {
                self.pressed_image = None;
                self.pressed_link = None;
                return SelectionEnd::Ignored;
            }
            if let Some(image_id) = self.pressed_image.take() {
                return SelectionEnd::Image(image_id);
            }
            if let Some(url) = self.pressed_link.take() {
                return SelectionEnd::Link(url);
            }
            return SelectionEnd::Click {
                column: sel.anchor.0,
                row: sel.anchor.1,
            };
        }
        self.selection_drag(column, row);
        self.selection_drag_position = None;
        match self.selection {
            None => SelectionEnd::Ignored,
            Some(sel) if !sel.dragging => {
                self.selection = None;
                SelectionEnd::Click {
                    column: sel.anchor.0,
                    row: sel.anchor.1,
                }
            }
            // Keep the selection so the highlight stays visible.
            Some(sel) => SelectionEnd::Copied(self.extract_selection_text(sel)),
        }
    }

    /// Reads the selected text back out of the rendered content by re-rendering
    /// the regions the selection covers into an off-screen buffer.
    fn extract_selection_text(&self, sel: Selection) -> String {
        let width = self.render_cache.width;
        if width == 0 {
            return String::new();
        }
        let ((_, sel_top), (_, sel_bottom)) = sel.ordered();
        let mut lines = vec![String::new(); (sel_bottom - sel_top) as usize + 1];

        let welcome = WelcomeMessage;
        let welcome_height = welcome.line_count(width);
        extract_region(&mut lines, &sel, sel_top, 0, welcome_height, width, |b| {
            (&welcome).render(b.area, b)
        });

        for &(index, top, bottom) in &self.item_layout {
            if let Some(entry) = self.render_cache.entries.get(index) {
                extract_region(
                    &mut lines,
                    &sel,
                    sel_top,
                    top,
                    bottom.saturating_sub(top),
                    width,
                    |b| match &entry.paragraph {
                        LiveParagraphContent::Paragraph(paragraph) => {
                            paragraph.as_ref().render(b.area, b)
                        }
                        LiveParagraphContent::Incremental(paragraph) => {
                            paragraph.render(b.area, b, 0)
                        }
                    },
                );
            }
        }
        for &(live_index, top, bottom) in &self.live_item_layout {
            if let Some((paragraph, _, _)) = self.live_paragraphs.get(live_index) {
                extract_region(
                    &mut lines,
                    &sel,
                    sel_top,
                    top,
                    bottom.saturating_sub(top),
                    width,
                    |b| match paragraph {
                        LiveParagraphContent::Paragraph(paragraph) => {
                            paragraph.as_ref().render(b.area, b)
                        }
                        LiveParagraphContent::Incremental(paragraph) => {
                            paragraph.render(b.area, b, 0)
                        }
                    },
                );
            }
        }
        if let (Some(text), Some((top, height))) =
            (self.pending_message.as_ref(), self.pending_layout)
        {
            let paragraph = PendingMessage::new(text).into_paragraph();
            extract_region(&mut lines, &sel, sel_top, top, height, width, |b| {
                (&paragraph).render(b.area, b)
            });
        }

        lines.join("\n")
    }

    /// Whether a turn is in flight (streaming a response or running tools), in
    /// which case new user input is queued rather than starting a new request.
    pub fn is_busy(&self) -> bool {
        self.receiving_response.is_some()
            || matches!(
                self.phase,
                ActivePhase::ToolRunning
                    | ActivePhase::Classifying
                    | ActivePhase::Checking
                    | ActivePhase::Compacting
                    | ActivePhase::Cancelling
            )
    }

    /// The shared conversation handle, for the runner task that drives a turn.
    pub fn shared_conversation(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<crate::conversation::Conversation>> {
        self.conversation.clone()
    }

    /// History indices changed; discard every index-keyed display artifact.
    pub fn history_indices_changed(&mut self) {
        self.render_cache = RenderCache::default();
        self.invalidate_image_previews();
        self.expanded_items.clear();
        self.invalidate_live_markdown();
    }

    /// Whether there is API-visible history worth compacting: any input/output
    /// item after the last `/compact` boundary.
    pub fn has_compactable_history(&self) -> bool {
        self.conversation.lock().unwrap().has_compactable_history()
    }

    pub fn response_started(&self) -> bool {
        self.receiving_response
            .as_ref()
            .is_some_and(crate::response::partial_response::PartialResponse::started)
    }

    pub fn compaction_cutoff(&self, keep_recent_turns: usize) -> Option<usize> {
        self.conversation
            .lock()
            .unwrap()
            .compaction_cutoff(keep_recent_turns)
    }

    pub fn compaction_cutoff_before(
        &self,
        keep_recent_turns: usize,
        stable_end: usize,
    ) -> Option<usize> {
        self.conversation
            .lock()
            .unwrap()
            .compaction_cutoff_before(keep_recent_turns, stable_end)
    }

    pub fn compaction_turn_count(&self, cutoff: usize) -> usize {
        self.conversation
            .lock()
            .unwrap()
            .compaction_turn_count(cutoff)
    }

    pub fn user_turns_after(&self, start: usize) -> usize {
        self.conversation.lock().unwrap().user_turns_after(start)
    }

    pub fn input_param_for_prefix(
        &self,
        cutoff: usize,
        current_model: &str,
        soul: Option<&str>,
        vision_enabled: bool,
    ) -> InputParam {
        crate::conversation::Conversation::prefix_snapshot(&self.conversation, cutoff)
            .input_param_for_prefix(cutoff, current_model, soul, vision_enabled)
    }

    /// A summary was installed in history, shifting subsequent display indices.
    pub fn history_compacted(&mut self) {
        self.render_cache = RenderCache::default();
        self.invalidate_image_previews();
        self.expanded_items.clear();
        self.expanded_tool_groups.clear();
        self.seen_tool_groups.clear();
        self.invalidate_live_markdown();
        self.stick_to_bottom = true;
    }

    /// Clear pending display state after the domain history was cleared.
    pub fn clear_view(&mut self) {
        self.render_cache = RenderCache::default();
        self.invalidate_image_previews();
        self.pending_message = None;
        self.expanded_items.clear();
        self.expanded_tool_groups.clear();
        self.seen_tool_groups.clear();
        self.live_expanded_items.clear();
        self.live_expanded_groups.clear();
        self.live_render_cache = None;
        self.invalidate_live_markdown();
        self.selection = None;
        self.stick_to_bottom = true;
    }

    /// Reset display caches after replacing the domain history.
    pub fn history_restored(&mut self) {
        self.render_cache = RenderCache::default();
        self.invalidate_image_previews();
        self.expanded_items.clear();
        self.expanded_tool_groups.clear();
        self.seen_tool_groups.clear();
        self.invalidate_live_markdown();
        self.stick_to_bottom = true;
    }

    pub fn history_truncated(&mut self) {
        self.abort_receiving();
        // The remaining item indices and their image-marker paragraphs may
        // have changed. Drop both sides together so cached markers never point
        // into a freshly cleared registry.
        self.render_cache = RenderCache::default();
        self.invalidate_image_previews();
        // `abort_receiving` intentionally preserves committed hand-offs when
        // there is no active response. Truncation changes absolute item
        // indices, so discard those hand-offs explicitly.
        self.invalidate_live_markdown();
        self.expanded_items.clear();
        self.expanded_tool_groups.clear();
        self.seen_tool_groups.clear();
        self.selection = None;
        self.stick_to_bottom = true;
    }

    /// A snapshot of the current conversation items (for persistence).
    pub fn items_snapshot(&self) -> Vec<MessageItem> {
        self.conversation.lock().unwrap().items.clone()
    }

    pub fn usage_summary(&self) -> crate::conversation::UsageSummary {
        self.conversation.lock().unwrap().usage_summary()
    }

    /// Start a fresh live-response generation. A previous response may already
    /// be committed while its final Markdown snapshot is still rendering, so
    /// keep those history keys/front paragraphs alive; only the active live
    /// response state is replaced.
    pub(crate) fn begin_live_response(&mut self) {
        self.live_markdown_generation = self.live_markdown_generation.wrapping_add(1);
        let history_keys: HashSet<&str> = self
            .live_markdown_history_keys
            .values()
            .map(String::as_str)
            .collect();
        self.live_markdown_front
            .retain(|key, _| history_keys.contains(key.as_str()));
        self.live_markdown_last_job.clear();
        self.live_markdown_finished_job.clear();
        self.live_render_cache = None;
        self.prune_live_markdown_history();
    }

    /// Invalidate the asynchronous front buffer at a response hand-off (or
    /// cancellation) boundary.
    fn invalidate_live_markdown(&mut self) {
        self.live_markdown_generation = self.live_markdown_generation.wrapping_add(1);
        self.live_markdown_front.clear();
        self.live_markdown_last_job.clear();
        self.live_markdown_finished_job.clear();
        self.live_markdown_history_keys.clear();
        self.live_markdown_history_last_job.clear();
        self.live_markdown_history_dirty.clear();
        self.live_markdown_history_revisions.clear();
        self.live_render_cache = None;
    }

    /// Invalidate only the currently receiving response. A later response can
    /// be cancelled while an earlier committed item is still being handed off
    /// to the worker; that historical front buffer must survive the abort.
    fn invalidate_active_live_markdown(&mut self) {
        self.live_markdown_generation = self.live_markdown_generation.wrapping_add(1);
        let history_keys: HashSet<&str> = self
            .live_markdown_history_keys
            .values()
            .map(String::as_str)
            .collect();
        self.live_markdown_front
            .retain(|key, _| history_keys.contains(key.as_str()));
        self.live_markdown_last_job.clear();
        self.live_markdown_finished_job.clear();
        self.live_render_cache = None;
    }

    /// Keep the asynchronous hand-off bounded. The ordinary historical
    /// RenderCache already owns paragraphs for items that have been laid out;
    /// retaining every completed live snapshot forever would duplicate those
    /// paragraphs for the whole transcript. Preserve explicitly expanded
    /// items and the newest entries, and let an older item fall back to the
    /// normal cache/build path if it is expanded much later.
    fn prune_live_markdown_history(&mut self) {
        const MAX_HISTORY_ITEMS: usize = 64;
        if self.live_markdown_history_keys.len() <= MAX_HISTORY_ITEMS {
            return;
        }

        let mut keep = HashSet::new();
        for &index in &self.expanded_items {
            if self.live_markdown_history_keys.contains_key(&index) {
                keep.insert(index);
            }
        }
        let mut newest: Vec<usize> = self.live_markdown_history_keys.keys().copied().collect();
        newest.sort_unstable_by(|left, right| right.cmp(left));
        for index in newest {
            if keep.len() >= MAX_HISTORY_ITEMS {
                break;
            }
            keep.insert(index);
        }

        let removed: Vec<usize> = self
            .live_markdown_history_keys
            .keys()
            .copied()
            .filter(|index| !keep.contains(index))
            .collect();
        for index in removed {
            if let Some(key) = self.live_markdown_history_keys.remove(&index) {
                self.live_markdown_front.remove(&key);
            }
            self.live_markdown_history_last_job.remove(&index);
            self.live_markdown_history_dirty.remove(&index);
            self.live_markdown_history_revisions.remove(&index);
        }
    }

    /// Consume the newest completed background result. Results are accepted
    /// only for the active generation/width and never regress an already
    /// visible revision.
    pub(crate) fn poll_live_markdown_results(&mut self, width: u16) {
        loop {
            let Some(result) = self
                .live_markdown_worker
                .as_ref()
                .and_then(LiveMarkdownWorker::take_result)
            else {
                break;
            };
            let is_history_result = self
                .live_markdown_history_keys
                .values()
                .any(|key| key == &result.key);
            if result.width != width
                || (!is_history_result && result.generation != self.live_markdown_generation)
            {
                continue;
            }
            let history_index = self
                .live_markdown_history_keys
                .iter()
                .find_map(|(&index, key)| (key == &result.key).then_some(index));
            let accept = self
                .live_markdown_front
                .get(&result.key)
                .is_none_or(|front| {
                    result.request_id >= front.request_id
                        && (result.revision >= front.revision || result.expanded != front.expanded)
                });
            if accept {
                self.live_markdown_front.insert(result.key.clone(), result);
                if let Some(history_index) = history_index {
                    // A committed item may currently be represented by a
                    // one-line placeholder in the historical cache. Mark
                    // only that item dirty; unrelated old Markdown remains
                    // cached and will not be reparsed on the next frame.
                    self.live_markdown_history_dirty.insert(history_index);
                }
                // A live Explore paragraph may embed this reasoning item.
                // Rebuild only the cheap group assembly on the next frame;
                // the Markdown work itself has already completed off-thread.
                self.live_render_cache = None;
            }
        }
    }

    /// Submit changed Markdown items to the worker. The request owns its
    /// `OutputItem`, so the worker never borrows mutable stream state or the
    /// conversation lock. The worker keeps one pending job per item, allowing
    /// multiple reasoning blocks to make progress without starving each other.
    fn queue_live_markdown_jobs(&mut self, width: u16) {
        if width == 0 {
            return;
        }
        let generation = self.live_markdown_generation;
        let frame_count = self.frame_count;
        let mut jobs = Vec::new();
        let worker = self.live_markdown_worker.as_ref();
        if let Some(response) = self.receiving_response.as_ref() {
            for (index, item, in_progress, revision) in response.markdown_items() {
                let Some(key) = live_response_message_key(item, index, generation) else {
                    continue;
                };
                let expanded = self.expand_all || self.live_expanded_items.contains(&index);
                let job_key = (generation, revision, width, expanded);
                if self.live_markdown_last_job.get(&key) == Some(&job_key) {
                    continue;
                }
                if !in_progress
                    && self.live_markdown_finished_job.get(&key)
                        == Some(&(revision, width, expanded))
                {
                    continue;
                }
                if worker.is_some_and(|worker| {
                    worker.has_pending_view(&key, generation, width, expanded)
                }) {
                    continue;
                }
                jobs.push((
                    key.clone(),
                    LiveMarkdownJob {
                        key,
                        request_id: 0,
                        generation,
                        revision,
                        width,
                        item: item.clone(),
                        in_progress,
                        expanded,
                        frame_count,
                    },
                    job_key,
                    !in_progress,
                ));
            }
        }
        if jobs.is_empty() {
            return;
        }
        for (key, _, job_key, finished) in &jobs {
            self.live_markdown_last_job.insert(key.clone(), *job_key);
            if *finished {
                let (_, revision, width, expanded) = job_key;
                self.live_markdown_finished_job
                    .insert(key.clone(), (*revision, *width, *expanded));
            }
        }
        let worker = self
            .live_markdown_worker
            .get_or_insert_with(LiveMarkdownWorker::new);
        for (_, job, _, _) in jobs {
            worker.submit(job);
        }
    }

    /// Reflow a just-committed Markdown item after a resize or a post-commit
    /// expand/collapse click. The raw item is cloned once and sent to the same
    /// worker; the historical renderer keeps its previous snapshot (or a
    /// placeholder) until the result arrives.
    pub(crate) fn queue_committed_markdown_jobs(&mut self, items: &[MessageItem], width: u16) {
        // Keep the single worker focused on the response currently arriving.
        // While live output items exist, a resize backlog must wait for the
        // turn boundary, or it could delay the live reasoning snapshot. An
        // expand/collapse click is a different matter: it is one job, and
        // skipping it leaves the clicked block stuck on its old front snapshot
        // until the response finishes — the toggle registers, the screen does
        // not, and the user keeps clicking. Items without a snapshot stay
        // deferred; they are mid-reflow after a resize.
        let live_output_started = self
            .receiving_response
            .as_ref()
            .is_some_and(|response| !response.message_item_refs().is_empty());
        if width == 0 || self.live_markdown_history_keys.is_empty() {
            return;
        }
        let generation = self.live_markdown_generation;
        // A resize can invalidate many committed hand-offs at once. Limit the
        // amount of raw Markdown copied from the conversation on one UI
        // frame; the remaining candidates stay discoverable on the next
        // frame, while the worker continues consuming the bounded queue.
        const MAX_COMMITTED_JOBS_PER_FRAME: usize = 1;
        let mut candidates = Vec::new();
        let worker = self.live_markdown_worker.as_ref();
        for (&index, key) in &self.live_markdown_history_keys {
            let Some(MessageItem::Output(item)) = items.get(index) else {
                continue;
            };
            if !matches!(item, OutputItem::Message(_) | OutputItem::Reasoning(_)) {
                continue;
            }
            let expanded = self.expand_all || self.expanded_items.contains(&index);
            let snapshot = self.live_markdown_front.get(key);
            if snapshot.is_some_and(|snapshot| {
                let required_revision = self
                    .live_markdown_history_revisions
                    .get(&index)
                    .copied()
                    .unwrap_or_default();
                snapshot.width == width
                    && snapshot.expanded == expanded
                    && !snapshot.in_progress
                    && snapshot.revision >= required_revision
            }) {
                continue;
            }
            let expansion_toggled = snapshot.is_some_and(|snapshot| snapshot.expanded != expanded);
            if live_output_started && !expansion_toggled {
                continue;
            }
            if self.live_markdown_history_last_job.get(&index) == Some(&(width, expanded)) {
                continue;
            }
            let revision = self
                .live_markdown_history_revisions
                .get(&index)
                .copied()
                .unwrap_or_else(|| {
                    self.live_markdown_front
                        .get(key)
                        .map_or(0, |snapshot| snapshot.revision)
                });
            if worker
                .is_some_and(|worker| worker.has_pending_view(key, generation, width, expanded))
            {
                continue;
            }
            candidates.push((index, key.clone(), expanded, revision));
        }
        // Prefer an item the user explicitly expanded, then the newest
        // history item. HashMap iteration order must not decide which visible
        // block gets its background render first.
        candidates.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| right.0.cmp(&left.0)));
        let mut jobs = Vec::with_capacity(candidates.len().min(MAX_COMMITTED_JOBS_PER_FRAME));
        for (index, key, expanded, revision) in
            candidates.into_iter().take(MAX_COMMITTED_JOBS_PER_FRAME)
        {
            let Some(MessageItem::Output(item)) = items.get(index) else {
                continue;
            };
            jobs.push((
                index,
                key.clone(),
                LiveMarkdownJob {
                    key,
                    request_id: 0,
                    generation,
                    revision,
                    width,
                    item: item.clone(),
                    in_progress: false,
                    expanded,
                    frame_count: self.frame_count,
                },
                (width, expanded),
            ));
        }
        if jobs.is_empty() {
            return;
        }
        for (index, _, _, state) in &jobs {
            self.live_markdown_history_last_job.insert(*index, *state);
        }
        let worker = self
            .live_markdown_worker
            .get_or_insert_with(LiveMarkdownWorker::new);
        for (_, _, job, _) in jobs {
            worker.submit(job);
        }
    }

    /// Called at the beginning of a frame, after the viewport width is known.
    /// Width changes invalidate the front buffer and schedule a fresh snapshot;
    /// otherwise only a newly changed stream revision is submitted.
    pub(crate) fn prepare_live_markdown(&mut self, width: u16) {
        self.poll_live_markdown_results(width);
        if self.live_markdown_width != width {
            self.live_markdown_width = width;
            self.live_markdown_front.clear();
            self.live_markdown_last_job.clear();
            self.live_markdown_finished_job.clear();
            self.live_markdown_history_last_job.clear();
            self.live_markdown_history_dirty.clear();
        }
        self.queue_live_markdown_jobs(width);
    }

    /// The runner committed the streamed response to the shared conversation:
    /// drop the live in-progress view so the same content isn't rendered twice,
    /// transferring live expanded state onto the now-committed items (which sit
    /// at the tail of the conversation).
    pub fn commit_live(&mut self) {
        self.live_render_cache = None;
        let Some(partial) = self.receiving_response.take() else {
            self.invalidate_live_markdown();
            return;
        };
        let committed = partial.items.iter().flatten().count();
        let base_index = self
            .conversation
            .lock()
            .unwrap()
            .items
            .len()
            .saturating_sub(committed);
        for (live_index, _, _, revision) in partial.markdown_items() {
            self.live_markdown_history_revisions
                .insert(base_index + live_index, revision);
        }
        for (live_index, item) in partial.items.iter().flatten().enumerate() {
            if matches!(item, OutputItem::Message(_) | OutputItem::Reasoning(_))
                && let Some(key) =
                    live_response_message_key(item, live_index, self.live_markdown_generation)
            {
                self.live_markdown_history_keys
                    .insert(base_index + live_index, key);
            }
        }
        for &live_idx in &self.live_expanded_items {
            self.expanded_items.insert(base_index + live_idx);
        }
        self.live_expanded_items.clear();
        // Live groups carry the same keys (first call's protocol id) as the
        // committed ones, so keep any user expansion across the swap.
        self.expanded_tool_groups
            .extend(self.live_expanded_groups.drain());
        // Keep the generation/front snapshots alive so the historical cache
        // can consume them asynchronously. A subsequent response bumps the
        // generation but retains the bounded historical hand-off.
        self.live_markdown_last_job.clear();
        self.live_markdown_finished_job.clear();
        self.live_markdown_history_last_job.clear();
        self.live_markdown_history_dirty.clear();
        self.prune_live_markdown_history();
    }

    /// Transfer display caches using the runner's authoritative archive mapping.
    /// Filtering can move items; keys still address their original live slots.
    pub fn commit_aborted_live(&mut self, start: usize, retained_indices: &[usize]) {
        self.live_render_cache = None;
        let Some(partial) = self.receiving_response.take() else {
            return;
        };
        let items: Vec<_> = partial.items.iter().flatten().collect();
        let revisions: std::collections::HashMap<_, _> = partial
            .markdown_items()
            .map(|(index, _, _, revision)| (index, revision))
            .collect();
        for (offset, &live_index) in retained_indices.iter().enumerate() {
            let Some(item) = items.get(live_index) else {
                continue;
            };
            let history_index = start + offset;
            if let Some(key) =
                live_response_message_key(item, live_index, self.live_markdown_generation)
            {
                self.live_markdown_history_keys.insert(history_index, key);
                self.live_markdown_history_revisions.insert(
                    history_index,
                    revisions.get(&live_index).copied().unwrap_or(0),
                );
            }
            if self.live_expanded_items.contains(&live_index) {
                self.expanded_items.insert(history_index);
            }
        }
        self.expanded_tool_groups
            .extend(self.live_expanded_groups.drain());
        self.live_expanded_items.clear();
        self.live_markdown_last_job.clear();
        self.live_markdown_finished_job.clear();
        self.live_markdown_history_last_job.clear();
        self.live_markdown_history_dirty.clear();
        self.prune_live_markdown_history();
    }

    /// Drop an uncommitted display copy. Only the runner archives model output.
    pub fn abort_receiving(&mut self) {
        self.live_render_cache = None;
        // TurnFinished also follows commit notifications; retain their hand-off.
        if self.receiving_response.take().is_none() {
            return;
        }
        self.invalidate_active_live_markdown();
        self.live_expanded_items.clear();
        self.live_expanded_groups.clear();
    }

    pub fn scroll_to_bottom(&mut self) {
        self.stick_to_bottom = true;
        self.scroll_view_state.scroll_to_bottom();
        self.note_scroll_activity();
    }

    pub(crate) fn scroll_to_top(&mut self) {
        self.stick_to_bottom = false;
        self.scroll_view_state.scroll_to_top();
        self.note_scroll_activity();
    }

    pub(crate) fn scroll_up_by(&mut self, lines: usize) {
        self.stick_to_bottom = false;
        for _ in 0..lines {
            self.scroll_view_state.scroll_up();
        }
        self.note_scroll_activity();
    }

    pub(crate) fn scroll_down_by(&mut self, lines: usize) {
        for _ in 0..lines {
            self.scroll_view_state.scroll_down();
        }
        if self.scroll_view_state.is_at_bottom() {
            self.stick_to_bottom = true;
        }
        self.note_scroll_activity();
    }

    pub fn is_at_bottom(&self) -> bool {
        self.scroll_view_state.is_at_bottom()
    }

    /// Record the "jump to bottom" indicator's screen area for this frame.
    pub(crate) fn set_jump_button(&mut self, area: Option<Rect>) {
        self.jump_button = area;
    }

    /// Whether a click at `(column, row)` lands on the jump-to-bottom indicator.
    pub fn jump_button_hit(&self, column: u16, row: u16) -> bool {
        self.jump_button.is_some_and(|b| {
            column >= b.x && column < b.x + b.width && row >= b.y && row < b.y + b.height
        })
    }

    pub(crate) fn jump_button_hovered(&self) -> bool {
        self.pointer_position
            .is_some_and(|(column, row)| self.jump_button_hit(column, row))
    }

    pub(crate) fn jump_button_pressed(&self) -> bool {
        self.jump_button_hovered()
            && self.pointer_pressed == Some(ConversationPointerTarget::JumpButton)
    }

    pub(crate) fn jump_button_activates_at(&self, column: u16, row: u16) -> bool {
        self.pointer_pressed == Some(ConversationPointerTarget::JumpButton)
            && self.jump_button_hit(column, row)
    }

    pub fn scroll_up(&mut self) {
        // Stop following the bottom so incoming content doesn't yank the view back.
        self.stick_to_bottom = false;
        let lines = self.accelerated_lines();
        for _ in 0..lines {
            self.scroll_view_state.scroll_up();
        }
        self.note_scroll_activity();
    }

    pub fn scroll_down(&mut self) {
        let lines = self.accelerated_lines();
        for _ in 0..lines {
            self.scroll_view_state.scroll_down();
        }
        // Reaching the bottom again re-enables auto-follow.
        if self.scroll_view_state.is_at_bottom() {
            self.stick_to_bottom = true;
        }
        self.note_scroll_activity();
    }

    /// Mark that the user just scrolled, so the overlay scrollbar stays visible
    /// for a short window (see [`SCROLLBAR_VISIBLE_MS`]). Field-only so the
    /// renderer can call it while other fields are mutably borrowed.
    pub(crate) fn note_scroll_activity(&mut self) {
        note_scroll_activity_field(&mut self.last_scroll_activity_at);
    }

    /// Whether the scrollbar thumb should be painted this frame: only while
    /// the last scroll interaction is still recent.
    pub(crate) fn scrollbar_recently_active(&self) -> bool {
        self.last_scroll_activity_at
            .is_some_and(|t| t.elapsed().as_millis() < SCROLLBAR_VISIBLE_MS)
    }

    /// Return the number of lines to scroll, accelerating if scrolls are
    /// consecutive and fast.
    fn accelerated_lines(&mut self) -> usize {
        let now = std::time::Instant::now();
        let since_last = self
            .last_scroll_at
            .map_or(u128::MAX, |t| now.duration_since(t).as_millis());
        self.last_scroll_at = Some(now);
        if since_last < SCROLL_ACCEL_WINDOW_MS {
            SCROLL_LINES_MAX
        } else {
            SCROLL_LINES_BASE
        }
    }

    /// Scroll up by roughly one viewport page.
    pub fn scroll_page_up(&mut self) {
        self.stick_to_bottom = false;
        self.scroll_view_state.scroll_page_up();
        self.note_scroll_activity();
    }

    /// Scroll down by roughly one viewport page.
    pub fn scroll_page_down(&mut self) {
        self.scroll_view_state.scroll_page_down();
        if self.scroll_view_state.is_at_bottom() {
            self.stick_to_bottom = true;
        }
        self.note_scroll_activity();
    }

    /// Fold a streaming chunk into the live view. Rendering-only: the runner
    /// owns the authoritative folding and commits the finished response to the
    /// shared conversation itself — the live copy here just shows tokens as
    /// they arrive, and is dropped on [`ConversationPanel::commit_live`].
    pub fn handle_response_stream_event(&mut self, response_stream_event: ResponseStreamEvent) {
        let receiving_response = self
            .receiving_response
            .as_mut()
            .expect("handle_response_stream_event called with no receiving_response");
        receiving_response.handle_response_stream_event(response_stream_event);
    }

    /// Build the API request input from the conversation history. Delegates to
    /// [`crate::conversation::Conversation::to_input_param`] — the history-shaping logic lives on the
    /// model so the headless runner produces byte-identical requests.
    pub fn get_input_param(
        &self,
        current_model: &str,
        skill_prompt: Option<&str>,
        plan_prompt: Option<&str>,
        coauthor: Option<&str>,
        vision_enabled: bool,
    ) -> InputParam {
        self.conversation
            .lock()
            .unwrap()
            .to_input_param_with_vision(
                current_model,
                skill_prompt,
                plan_prompt,
                coauthor,
                vision_enabled,
            )
    }

    pub fn image_count(&self) -> usize {
        self.conversation.lock().unwrap().image_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::CancellationToken;
    use async_openai::types::responses::{
        InputContent, InputMessage, InputRole, OutputStatus, ReasoningItem,
    };
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;

    use async_openai::types::responses::MessageItem as ApiMessageItem;

    fn user_message(text: &str) -> ApiMessageItem {
        ApiMessageItem::Input(InputMessage {
            content: vec![InputContent::InputText(text.into())],
            role: InputRole::User,
            status: Some(OutputStatus::Completed),
        })
    }

    #[test]
    fn details_clicks_resolve_historical_turns_and_ignore_leading_entries() {
        let mut panel = ConversationPanel::new();
        {
            let mut conversation = panel.conversation.lock().unwrap();
            conversation.restore_items(Vec::new());
            for prompt in [None, Some("first turn"), Some("second turn")] {
                if let Some(prompt) = prompt {
                    conversation.add_input_message(user_message(prompt));
                }
                conversation.add_input_message(ApiMessageItem::Input(InputMessage {
                    content: vec![InputContent::InputText(
                        "Relevant memories from previous sessions:\n- [preference] (saved) text"
                            .into(),
                    )],
                    role: InputRole::Developer,
                    status: Some(OutputStatus::Completed),
                }));
                conversation.items.push(MessageItem::Usage(13, 7, 5, None));
            }
        }
        let area = Rect::new(0, 0, 80, 30);
        (&mut panel).render(area, &mut Buffer::empty(area));
        for (index, expected) in [
            (0, None),
            (1, None),
            (2, None),
            (3, Some(0)),
            (4, Some(0)),
            (5, None),
            (6, Some(1)),
            (7, Some(1)),
        ] {
            let &(_, top, bottom) = panel
                .item_layout
                .iter()
                .find(|&&(entry, _, _)| entry == index)
                .unwrap();
            assert_eq!(panel.details_turn_at_buffer(0, top), expected);
            assert_eq!(panel.details_turn_at_buffer(20, bottom - 1), expected);
        }
        assert_eq!(panel.details_turn_at_buffer(0, u16::MAX), None);
        assert!(panel.expanded_items.is_empty());

        let &(_, top, _) = panel
            .item_layout
            .iter()
            .find(|&&(index, _, _)| index == 4)
            .unwrap();
        panel.render_cache.entries[4].copy_buttons = Arc::new(vec![CodeCopyButton {
            row: 0,
            x_start: 8,
            x_end: 14,
            content: "code".into(),
        }]);
        assert_eq!(panel.details_turn_at_buffer(8, top), None);
        assert_eq!(panel.details_turn_at_buffer(14, top), Some(0));
        panel.handle_buffer_click(0, top).unwrap();
        assert!(panel.expanded_items.contains(&4));
        assert_eq!(panel.details_turn_at_buffer(0, top), Some(0));
    }

    #[test]
    fn render_does_not_panic_and_scroll_up_moves_the_view() {
        let mut panel = ConversationPanel::new();
        for i in 0..40 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_input_message(user_message(&format!("message number {i}")));
            panel.scroll_to_bottom();
        }

        let area = Rect::new(0, 0, 40, 10);

        // Initial render sticks to the bottom.
        let mut buf = Buffer::empty(area);
        (&mut panel).render(area, &mut buf);
        let bottom = panel.scroll_view_state.offset().y;
        assert!(bottom > 0, "content taller than viewport should scroll");

        // Scrolling up should move the view up and stay there across renders.
        panel.scroll_up();
        let mut buf2 = Buffer::empty(area);
        (&mut panel).render(area, &mut buf2);
        let after = panel.scroll_view_state.offset().y;
        assert!(
            after < bottom,
            "offset should decrease: {bottom} -> {after}"
        );
        assert!(!panel.stick_to_bottom, "scrolling up disables auto-follow");
    }

    #[test]
    fn replacing_history_drops_cache_even_when_versions_match() {
        for clear in [true, false] {
            let mut panel = ConversationPanel::new();
            panel.conversation.lock().unwrap().restore_items(Vec::new());
            panel
                .conversation
                .lock()
                .unwrap()
                .add_input_message(user_message("old text"));
            let area = Rect::new(0, 0, 60, 20);
            (&mut panel).render(area, &mut Buffer::empty(area));
            assert!(!panel.render_cache.entries.is_empty());
            let mut replacement = crate::conversation::Conversation::new();
            replacement.restore_items(Vec::new());
            replacement.add_input_message(user_message("new text"));
            assert_eq!(
                replacement.mutation_version,
                panel.conversation.lock().unwrap().mutation_version
            );
            panel.conversation = Arc::new(std::sync::Mutex::new(replacement));
            if clear {
                panel.clear_view();
            } else {
                panel.history_restored();
            }
            assert!(panel.render_cache.entries.is_empty());
            let mut buffer = Buffer::empty(area);
            (&mut panel).render(area, &mut buffer);
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains("new text"));
            assert!(!text.contains("old text"));
        }
    }

    #[test]
    fn view_notifications_preserve_history_and_usage() {
        let conversation = Arc::new(std::sync::Mutex::new(
            crate::conversation::Conversation::new(),
        ));
        {
            let mut history = conversation.lock().unwrap();
            history.add_input_message(user_message("retained input"));
            history.add_warning_string("retained warning");
            history.add_usage(13, 7, 5);
            history.record_response_usage(None);
            history.recalled_memories = Some(2);
        }
        let before = format!("{:?}", conversation.lock().unwrap());
        let mut panel = ConversationPanel::from_shared(conversation.clone());
        panel.expanded_items.insert(0);
        panel.expanded_tool_groups.insert("group".into());
        panel.live_markdown_history_keys.insert(0, "stale".into());
        panel.scroll_to_bottom();
        panel.history_indices_changed();
        assert!(panel.expanded_items.is_empty());
        assert!(panel.live_markdown_history_keys.is_empty());
        panel.history_compacted();
        assert!(panel.expanded_tool_groups.is_empty());
        panel.history_restored();
        panel.history_truncated();
        panel.clear_view();
        assert!(panel.stick_to_bottom);
        assert_eq!(format!("{:?}", conversation.lock().unwrap()), before);
    }

    #[test]
    fn flushing_usage_preserves_manual_scroll_position() {
        let mut panel = ConversationPanel::new();
        for i in 0..40 {
            panel
                .conversation
                .lock()
                .unwrap()
                .add_input_message(user_message(&format!("message number {i}")));
            panel.scroll_to_bottom();
        }
        let area = Rect::new(0, 0, 40, 10);

        (&mut panel).render(area, &mut Buffer::empty(area));
        panel.scroll_up_by(5);
        (&mut panel).render(area, &mut Buffer::empty(area));
        let before = panel.scroll_view_state.offset().y;

        panel.conversation.lock().unwrap().add_usage(13, 7, 5);
        panel.conversation.lock().unwrap().flush_usage();
        (&mut panel).render(area, &mut Buffer::empty(area));

        assert!(!panel.stick_to_bottom);
        assert_eq!(panel.scroll_view_state.offset().y, before);
    }

    #[test]
    fn scrollbar_track_click_and_drag_map_to_virtual_offset() {
        let mut panel = ConversationPanel::new();
        panel.scroll_view_state.update(1_000, 100);
        panel.update_scrollbar_geometry(Rect::new(79, 5, 1, 20));

        assert_eq!(panel.scrollbar_thumb(), Some(Rect::new(79, 5, 1, 2)));
        assert!(panel.begin_scrollbar_drag(79, 15));
        let middle = panel.scroll_view_state.offset().y;
        assert!((400..=500).contains(&middle), "middle offset: {middle}");
        assert!(panel.drag_scrollbar(24));
        assert_eq!(panel.scroll_view_state.offset().y, 900);
        assert!(panel.is_at_bottom());
        assert!(panel.end_scrollbar_drag());
        assert!(!panel.scrollbar_dragging());
    }

    #[test]
    fn grabbing_scrollbar_thumb_preserves_its_relative_position() {
        let mut panel = ConversationPanel::new();
        panel.scroll_view_state.update(1_000, 100);
        panel.update_scrollbar_geometry(Rect::new(79, 5, 1, 20));

        assert!(panel.begin_scrollbar_drag(79, 6));
        assert_eq!(panel.scroll_view_state.offset().y, 0);
        assert!(panel.drag_scrollbar(24));
        assert_eq!(panel.scroll_view_state.offset().y, 900);
        assert!(panel.end_scrollbar_drag());
    }

    #[test]
    fn virtual_scroll_state_clamps_without_a_content_buffer() {
        let mut state = ConversationScrollState::default();
        state.update(10_000, 20);
        state.scroll_to_bottom();
        assert_eq!(state.offset().y, 9_980);
        assert!(state.is_at_bottom());

        state.scroll_page_up();
        assert_eq!(state.offset().y, 9_961);
        assert!(!state.is_at_bottom());

        state.update(10, 20);
        assert_eq!(state.offset().y, 0);
        assert!(state.is_at_bottom());
    }

    #[test]
    fn stationary_release_uses_mouse_down_position_when_streaming_moves_the_view() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);
        panel.view_offset = 20;
        panel.tool_group_layout.push(ToolGroupLayout {
            key: "group".into(),
            top: 23,
            bottom: 30,
            member_headers: vec![
                MemberHeader {
                    index: 7,
                    top: 24,
                    bottom: 25,
                },
                MemberHeader {
                    index: 9,
                    top: 28,
                    bottom: 29,
                },
            ],
            live_index_base: None,
        });

        panel.pointer_down(3, 4);
        panel.selection_begin(3, 4);
        panel.view_offset = 24;

        let SelectionEnd::Click { column, row } = panel.selection_end(3, 4) else {
            panic!("stationary release should remain a click");
        };
        assert_eq!((column, row), (3, 24));
        panel.handle_buffer_click(column, row).unwrap();
        assert!(panel.expanded_items.contains(&7));
        assert!(!panel.expanded_items.contains(&9));
    }

    #[test]
    fn tool_group_pointer_hits_full_parent_and_indented_child_cards_with_scrolling() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.view_offset = 20;
        panel.tool_group_layout.push(ToolGroupLayout {
            key: "group".into(),
            top: 23,
            bottom: 30,
            member_headers: vec![MemberHeader {
                index: 7,
                top: 25,
                bottom: 28,
            }],
            live_index_base: None,
        });

        let group = panel.pointer_hit_screen(8, 6).unwrap();
        assert_eq!(
            group.target,
            ConversationPointerTarget::GroupHeader {
                live: false,
                layout: 0
            }
        );
        assert_eq!(group.rect, Rect::new(0, 23, 40, 7));

        let member = panel.pointer_hit_screen(8, 9).unwrap();
        assert_eq!(
            member.target,
            ConversationPointerTarget::GroupMember {
                live: false,
                layout: 0,
                member: 0
            }
        );
        assert_eq!(member.rect, Rect::new(MEMBER_INDENT, 25, 38, 3));

        // The child's left gutter and the remaining group body still belong to
        // the outer card, while a point outside the viewport hits nothing.
        assert_eq!(panel.pointer_hit_screen(7, 9).unwrap().target, group.target);
        assert!(panel.pointer_hit_screen(8, 13).is_none());

        panel.handle_click(7, 9).unwrap();
        assert!(panel.expanded_tool_groups.contains("group"));
        assert!(!panel.expanded_items.contains(&7));
        panel.handle_click(8, 9).unwrap();
        assert!(panel.expanded_items.contains(&7));
        assert!(panel.expanded_tool_groups.contains("group"));

        panel.pointer_down(8, 9);
        assert!(panel.pointer_is_pressed(member.target));
        panel.pointer_dragged(9, 9);
        assert!(!panel.pointer_is_pressed(member.target));
    }

    #[test]
    fn image_preview_click_is_distinct_from_drag_selection() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.view_offset = 20;
        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 7,
            area: Rect::new(11, 6, 8, 3),
        }]);

        let hit = panel.pointer_hit_screen(12, 7).expect("image hit");
        assert_eq!(hit.target, ConversationPointerTarget::Image { image_id: 7 });
        panel.pointer_moved(12, 7);
        assert_eq!(panel.hovered_image_id(), Some(7));
        assert!(
            !panel.interaction_animation_active(),
            "image pixels must not receive animated hover background colors"
        );
        panel.pointer_down(12, 7);
        panel.selection_begin(12, 7);
        assert!(matches!(panel.selection_end(12, 7), SelectionEnd::Image(7)));
        panel.pointer_up(12, 7);

        panel.pointer_down(12, 7);
        panel.selection_begin(12, 7);
        panel.selection_drag(13, 7);
        assert!(matches!(
            panel.selection_end(13, 7),
            SelectionEnd::Copied(_)
        ));
    }

    #[test]
    fn invalidating_image_previews_cancels_a_pressed_image_id() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 0,
            area: Rect::new(11, 6, 8, 3),
        }]);
        panel.pointer_down(12, 7);
        panel.selection_begin(12, 7);

        panel.invalidate_image_previews();
        // A new registry may immediately reuse image id 0. The mouse-up from
        // the old generation must not open whichever image inherited that id.
        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 0,
            area: Rect::new(11, 6, 8, 3),
        }]);

        assert!(!matches!(
            panel.selection_end(12, 7),
            SelectionEnd::Image(_)
        ));
    }

    #[test]
    fn a_target_created_after_mouse_down_is_not_activated() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.pointer_down(12, 7);
        panel.selection_begin(12, 7);

        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 7,
            area: Rect::new(11, 6, 8, 3),
        }]);

        assert!(matches!(panel.selection_end(12, 7), SelectionEnd::Ignored));
    }

    #[test]
    fn replacing_a_pressed_target_cancels_activation() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 7,
            area: Rect::new(11, 6, 8, 3),
        }]);
        panel.pointer_down(12, 7);
        panel.selection_begin(12, 7);

        panel.set_image_placements(vec![crate::ui::image_preview::ImagePlacement {
            image_id: 8,
            area: Rect::new(11, 6, 8, 3),
        }]);

        assert!(matches!(panel.selection_end(12, 7), SelectionEnd::Ignored));
    }

    #[test]
    fn copied_feedback_has_a_bounded_visible_lifetime() {
        let mut panel = ConversationPanel::new();
        assert!(!panel.copied_visible());
        panel.show_copied();
        assert!(panel.copied_visible());
        panel.copied_at = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(2))
                .expect("test instant supports two-second subtraction"),
        );
        assert!(!panel.copied_visible());
    }

    #[test]
    fn live_tool_and_copy_buttons_have_precise_pointer_targets() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(6, 3, 40, 10);
        panel.view_offset = 20;
        panel.live_tool_group_layout.push(ToolGroupLayout {
            key: "live-group".into(),
            top: 23,
            bottom: 27,
            member_headers: vec![MemberHeader {
                index: 0,
                top: 25,
                bottom: 27,
            }],
            live_index_base: Some(0),
        });
        panel.live_item_layout.push((0, 23, 27));
        panel.live_paragraphs.push((
            LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(""))),
            4,
            Arc::new(vec![CodeCopyButton {
                row: 2,
                x_start: 5,
                x_end: 11,
                content: "grouped live code".into(),
            }]),
        ));

        let group = panel.pointer_hit_screen(8, 6).unwrap();
        assert_eq!(
            group.target,
            ConversationPointerTarget::GroupHeader {
                live: true,
                layout: 0
            }
        );
        let member = panel.pointer_hit_screen(8, 8).unwrap();
        assert_eq!(
            member.target,
            ConversationPointerTarget::GroupMember {
                live: true,
                layout: 0,
                member: 0
            }
        );

        // An embedded control wins even where its row overlaps a nested card.
        let live_copy = panel.pointer_hit_screen(12, 8).unwrap();
        assert_eq!(
            live_copy.target,
            ConversationPointerTarget::LiveCopyButton { index: 0 }
        );
        assert_eq!(live_copy.rect, Rect::new(5, 25, 6, 1));

        panel.live_tool_group_layout.clear();
        assert!(panel.pointer_hit_screen(17, 8).is_none());

        panel.live_item_layout.clear();
        panel.tool_group_layout.push(ToolGroupLayout {
            key: "history-group".into(),
            top: 27,
            bottom: 29,
            member_headers: vec![MemberHeader {
                index: 0,
                top: 27,
                bottom: 29,
            }],
            live_index_base: None,
        });
        panel.item_layout.push((0, 27, 29));
        panel.render_cache.entries.push(CachedParagraph {
            paragraph: LiveParagraphContent::Paragraph(Arc::new(Paragraph::new(""))),
            height: 2,
            hidden: false,
            expanded: false,
            has_output: false,
            tool_title_modifier: Modifier::empty(),
            copy_buttons: Arc::new(vec![CodeCopyButton {
                row: 0,
                x_start: 8,
                x_end: 14,
                content: "history code".into(),
            }]),
            foldable: false,
            lazy: false,
            tool_group: None,
        });
        let history_copy = panel.pointer_hit_screen(15, 10).unwrap();
        assert_eq!(
            history_copy.target,
            ConversationPointerTarget::HistoryCopyButton { index: 0 }
        );
        assert_eq!(history_copy.rect, Rect::new(8, 27, 6, 1));
        panel.pointer_down(15, 10);
        assert!(panel.pointer_is_pressed(history_copy.target));
        panel.pointer_dragged(16, 10);
        assert!(!panel.pointer_is_pressed(history_copy.target));
    }

    #[test]
    fn drag_back_to_anchor_never_opens_a_link_or_clicks() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);
        panel.selection_begin(3, 4);
        panel.pressed_link = Some("https://example.test/".into());
        panel.selection_drag(8, 4);
        assert!(matches!(panel.selection_end(3, 4), SelectionEnd::Copied(_)));
    }

    #[test]
    fn dragging_back_to_the_anchor_moves_the_head_back() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);
        panel.selection_begin(3, 4);
        let anchor = panel.selection.as_ref().unwrap().anchor;
        panel.selection_drag(8, 4);
        panel.selection_drag(3, 4);
        assert_eq!(panel.selection.as_ref().unwrap().head, anchor);
    }

    #[test]
    fn stationary_link_keeps_the_pressed_destination_during_streaming() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);
        panel.selection_begin(3, 4);
        panel.pressed_link = Some("https://example.test/".into());
        panel.view_offset = 20;
        assert!(
            matches!(panel.selection_end(3, 4), SelectionEnd::Link(url) if url == "https://example.test/")
        );
    }

    #[test]
    fn mouse_movement_still_finishes_as_a_selection() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);

        panel.selection_begin(3, 4);
        panel.selection_drag(8, 4);

        assert!(matches!(panel.selection_end(8, 4), SelectionEnd::Copied(_)));
    }

    #[test]
    fn selection_at_top_edge_keeps_scrolling_without_mouse_motion() {
        let mut panel = ConversationPanel::new();
        panel.view_area = Rect::new(0, 0, 40, 10);
        panel.scroll_view_state.update(100, 10);
        panel.scroll_view_state.scroll_to_bottom();
        panel.view_offset = panel.scroll_view_state.offset().y;

        panel.selection_begin(3, 5);
        panel.selection_drag(3, 0);
        assert!(panel.selection_auto_scroll_active());

        let offset_after_drag = panel.scroll_view_state.offset().y;
        panel.view_offset = offset_after_drag;
        panel.selection_auto_scroll_tick();

        assert_eq!(panel.scroll_view_state.offset().y, offset_after_drag - 1);
        assert_eq!(panel.selection.unwrap().head, (3, offset_after_drag));

        panel.selection_end(3, 0);
        assert!(!panel.selection_auto_scroll_active());
    }

    #[test]
    fn clipped_paragraph_clone_is_reused_between_ticks() {
        let source = Arc::new(Paragraph::new("line\n".repeat(10_000)));
        let mut cache = ViewportParagraphCache::default();
        cache.begin_frame(9_900);

        let first = cache.scrolled(&source, 9_900);
        let second = cache.scrolled(&source, 9_900);

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn connecting_does_not_block_committed_reasoning_reflow() {
        let mut panel = ConversationPanel::new();
        panel
            .live_markdown_history_keys
            .insert(0, "generation:1:reasoning:done".into());
        panel.receiving_response = Some(PartialResponse::new(CancellationToken::new()));
        let items = vec![MessageItem::Output(OutputItem::Reasoning(ReasoningItem {
            id: Some("done".into()),
            summary: Vec::new(),
            content: None,
            encrypted_content: None,
            status: None,
        }))];

        panel.queue_committed_markdown_jobs(&items, 80);

        assert_eq!(
            panel.live_markdown_history_last_job.get(&0),
            Some(&(80, false))
        );
    }

    /// A finished front snapshot as the live worker leaves it for a
    /// committed history item after `commit_live`.
    fn committed_snapshot(key: &str, width: u16, expanded: bool) -> LiveMarkdownSnapshot {
        LiveMarkdownSnapshot {
            key: key.into(),
            request_id: 1,
            generation: 1,
            revision: 0,
            width,
            paragraph: Arc::new(Paragraph::new("")),
            incremental: None,
            height: 1,
            copy_buttons: Arc::new(Vec::new()),
            reasoning_text: None,
            in_progress: false,
            expanded,
        }
    }

    /// A committed reasoning block at index 0 while a new response is already
    /// streaming its own reasoning item.
    fn streaming_panel_with_committed_reasoning() -> (ConversationPanel, Vec<MessageItem>) {
        let mut panel = ConversationPanel::new();
        panel
            .live_markdown_history_keys
            .insert(0, "generation:1:reasoning:done".into());
        let mut partial = PartialResponse::new(CancellationToken::new());
        partial
            .items
            .push(Some(OutputItem::Reasoning(ReasoningItem {
                id: Some("live".into()),
                summary: Vec::new(),
                content: None,
                encrypted_content: None,
                status: None,
            })));
        panel.receiving_response = Some(partial);
        let items = vec![MessageItem::Output(OutputItem::Reasoning(ReasoningItem {
            id: Some("done".into()),
            summary: Vec::new(),
            content: None,
            encrypted_content: None,
            status: None,
        }))];
        (panel, items)
    }

    #[test]
    fn streaming_still_reflows_a_committed_block_the_user_toggled() {
        let (mut panel, items) = streaming_panel_with_committed_reasoning();
        // The front snapshot still shows the block expanded; the click has
        // already removed it from `expanded_items`.
        panel.live_markdown_front.insert(
            "generation:1:reasoning:done".into(),
            committed_snapshot("generation:1:reasoning:done", 80, true),
        );

        panel.queue_committed_markdown_jobs(&items, 80);

        assert_eq!(
            panel.live_markdown_history_last_job.get(&0),
            Some(&(80, false))
        );
    }

    #[test]
    fn streaming_defers_committed_reflows_the_user_did_not_ask_for() {
        let (mut panel, items) = streaming_panel_with_committed_reasoning();
        // A resize invalidated the snapshot; the expansion state is unchanged,
        // so this is backlog rather than a click waiting for its result.
        panel.live_markdown_front.insert(
            "generation:1:reasoning:done".into(),
            committed_snapshot("generation:1:reasoning:done", 60, false),
        );

        panel.queue_committed_markdown_jobs(&items, 80);

        assert_eq!(panel.live_markdown_history_last_job.get(&0), None);
    }

    #[test]
    fn abort_display_copy_never_writes_history() {
        let mut panel = ConversationPanel::new();
        let mut partial = PartialResponse::new(CancellationToken::new());
        partial
            .items
            .push(Some(OutputItem::Reasoning(ReasoningItem {
                id: Some("discarded".into()),
                summary: vec![],
                content: None,
                encrypted_content: None,
                status: None,
            })));
        partial.usage = Some((100, 20, 0));
        panel.receiving_response = Some(partial);
        panel.abort_receiving();
        assert!(panel.items_snapshot().is_empty());
        assert_eq!(panel.usage_summary().total_tokens(), 0);
    }

    #[test]
    fn aborted_archive_handoff_uses_runner_indices_without_recommitting() {
        let mut panel = ConversationPanel::new();
        let reasoning = OutputItem::Reasoning(ReasoningItem {
            id: Some("kept".into()),
            summary: vec![],
            content: None,
            encrypted_content: None,
            status: None,
        });
        let mut partial = PartialResponse::new(CancellationToken::new());
        // The first live slot was filtered by the runner. A hole does not
        // consume a compact live index.
        partial.items = vec![Some(reasoning.clone()), None, Some(reasoning.clone())];
        panel.receiving_response = Some(partial);
        panel.live_expanded_items.insert(1);
        panel
            .conversation
            .lock()
            .unwrap()
            .add_output(reasoning.clone());
        panel.commit_aborted_live(0, &[1]);
        assert_eq!(panel.items_snapshot().len(), 1);
        assert!(panel.expanded_items.contains(&0));
        assert_eq!(
            panel.live_markdown_history_keys.get(&0),
            live_response_message_key(&reasoning, 1, panel.live_markdown_generation).as_ref()
        );
        panel.abort_receiving();
        panel.commit_aborted_live(0, &[1]);
        assert_eq!(panel.items_snapshot().len(), 1);
        assert!(panel.live_markdown_history_keys.contains_key(&0));
    }

    #[test]
    fn abort_receiving_clears_busy_state() {
        let mut panel = ConversationPanel::new();
        panel.receiving_response = Some(PartialResponse::new(CancellationToken::new()));
        assert!(panel.is_busy(), "receiving a response is busy");

        panel.abort_receiving();

        assert!(panel.receiving_response.is_none());
        assert!(!panel.is_busy(), "aborting must clear the busy state");
    }

    #[test]
    fn abort_without_receiving_preserves_committed_markdown_handoff() {
        let mut panel = ConversationPanel::new();
        panel
            .live_markdown_history_keys
            .insert(0, "generation:1:reasoning:done".into());
        panel.abort_receiving();
        assert_eq!(
            panel.live_markdown_history_keys.get(&0).map(String::as_str),
            Some("generation:1:reasoning:done")
        );
    }

    #[test]
    fn aborting_a_new_response_preserves_older_markdown_handoff() {
        let mut panel = ConversationPanel::new();
        panel
            .live_markdown_history_keys
            .insert(0, "generation:1:reasoning:done".into());
        panel.receiving_response = Some(crate::response::partial_response::PartialResponse::new(
            crate::cancel::CancellationToken::new(),
        ));

        panel.abort_receiving();

        assert_eq!(
            panel.live_markdown_history_keys.get(&0).map(String::as_str),
            Some("generation:1:reasoning:done")
        );
    }

    #[test]
    fn is_busy_when_cancelling() {
        let mut panel = ConversationPanel::new();
        // A fresh panel is idle.
        assert!(!panel.is_busy());

        // Enter the Cancelling phase — Esc was pressed but the runner hasn't
        // finished yet. The panel must report busy so Enter queues rather than
        // starting a new operation.
        panel.phase = ActivePhase::Cancelling;
        assert!(panel.is_busy(), "Cancelling must be treated as busy");

        // After TurnFinished clears the phase, it goes back to idle.
        panel.phase = ActivePhase::None;
        assert!(!panel.is_busy());
    }

    #[test]
    fn is_busy_while_checking_diagnostics() {
        let mut panel = ConversationPanel::new();
        panel.phase = ActivePhase::Checking;
        assert!(
            panel.is_busy(),
            "diagnostics are part of the active turn lifecycle"
        );
    }
}
