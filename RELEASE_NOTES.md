### programmer v0.2.30

- Serve editor clients over the Agent Client Protocol. `programmer acp` speaks
  ACP JSON-RPC on stdin/stdout and runs each session on the full headless
  runtime, with memory, compaction, sub-agents and peers. Editors can create,
  load (TUI sessions included) and close sessions, pick the work mode and
  model, and see streamed text, thoughts, tool calls with file diffs, and the
  agent's plan. Approvals become permission requests, `ask_user` becomes an
  elicitation, skills become commands, and the client's MCP servers join the
  session. Runtime notices go to a `_programmer/status` notification instead
  of the conversation.
- Redesign the terminal UI. The title bar and emoji are gone, the palette is
  quieter with one accent color, recalled memories show inline as one row
  each, and `Ctrl+O` expands every detail at once. Management panels share
  one modal frame, and a new `/model` picker works with keyboard and mouse.
  The MCP panel shows each server's live state.
- Split the sidebar into `Now` and `Turns`. `Now` holds todos, background
  tasks, sub-agents, diagnostics and anything that needs attention; `Turns`
  shows one turn's recalled memories, approvals, system events, memory writes
  and usage, with a `‹ Turn n / m ›` switcher (arrows, or Left/Right while the
  sidebar has focus). Expanding a transcript row no longer switches the
  sidebar.
- Let runtime notes in the transcript (such as `Runtime interruption`)
  expand to the exact text the model received.
- Show `Cancelled` once a cancelled turn or `/compact` has actually stopped,
  instead of a "waiting for the active operation" line that stayed behind.
- `Ctrl+Z` with a queued message interrupts the active turn and sends the
  queued message right away.
- Keep the UI responsive in large sessions: sessions save on a background
  thread, and session lists, the session graph, Dream history, request
  building, classifier and memory context, and history walks no longer block
  the UI thread or hold the conversation lock. Dependencies build optimized in
  dev builds, which makes inline image decoding about eight times faster.
- Give pasted images a file path the agent can use. Each pasted image is saved
  under the session's image folder and announced to the model with its path,
  so it can reopen, copy or convert it; deleting a session deletes its images.
- Let automatic Dream merge and retire duplicate memories the way a preview
  does, and run a pass when a scope's memories grow by
  `dream_min_memory_growth` (default 20). The Dream history panel says what
  each run did, and tests can no longer write to the real memory directory.
- Let headless runs answer peer questions like the TUI, and tell both sides of
  a peer question whether the other is online.
- Fix the image viewer leaving a Kitty image on screen, clicks on thinking
  headers while a response streams, tool groups that absorbed an already-open
  call, and hover feedback on sidebar buttons and wrapped entries.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.29...v0.2.30

---

### programmer v0.2.29

- Give sub-agents their own workspace, tool allow-list and filesystem scope.
  `agent spawn` and `agent continue` accept `workspace`, `tools` and
  `filesystem: {read, write}`. A child's access is always the parent's current
  access intersected with the child's scope, recomputed on every check, so a
  parent that tightens its policy tightens every child at once. A child's
  `request_permission` goes to the parent instead of the user; the parent
  widens the child with `agent configure`, and asks the user first when it
  lacks the access itself. grep, blob, diagnostics and the process sandbox all
  enforce the child's scope.
- Let sub-agents work as a team. Children get a `team` tool to list peers,
  message each other and `ask_parent`, which blocks until the parent replies.
  The parent's `agent` tool gains `models` (searchable), `continue` (resume a
  finished child with its full context and, optionally, a different model,
  thinking level, workspace, tools or scope), `reply`, `send` and `configure`.
  The sidebar shows children that are waiting for their parent.
- Keep the KV cache warm when a child's workspace changes: the system prompt's
  working directory stays fixed until the next compaction, and the new
  workspace is announced in a runtime note instead.
- Tell the model who caused each tool outcome. Cancellations, denials and
  timeouts say whether the user, policy or runtime was responsible, whether
  work is still running, and what to do next; cancelling now kills the running
  command. Rewinds, restored workers, peer delegation status and headless
  timeouts or interrupts arrive as runtime notes that are never attributed to
  the user.
- Harden MCP calls: `isError` results are reported as failures, tool-call
  timeouts warn that the remote side may already have acted, and arguments
  that are not valid JSON are never sent.
- Record decision provenance in compaction summaries and reports, and keep
  command output and file contents out of the safety classifier's context.
- Preserve CRLF line endings when editing CRLF files.
- Fix stale content in scrolled copies of rebuilt live paragraphs, evict inline
  image encodings and decoded pixels by least-recent use with real size
  accounting, and paste copied image files from Finder instead of their icons.
- Fix filesystem scopes given as canonical Windows paths: the `\\?\` prefix
  was read as a glob wildcard and the scope root fell back to the child's
  workspace.

Upgrade note: when the process sandbox is off, a narrowed child loses
`command`, `task` and MCP tools unless `tools` lists them explicitly; kept
tools are not confined by the filesystem scope and rely on the safety
classifier. Processes that are already running keep the access they started
with after a scope is tightened, so narrowing a child with running tasks is
refused until those tasks are killed. The native sandbox can express only
directory and `dir/**` scopes; other globs make commands fail closed.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.28...v0.2.29

---

### programmer v0.2.28

- Redesign the terminal UI around a compact dark/light semantic palette, with
  denser conversation cards, sidebar sections, footer controls, status surfaces,
  management panels, a centered session title, and a responsive rounded welcome
  card whose shortcut hint remains legible in both themes and narrow terminals.
- Add comprehensive mouse interaction: scroll the surface under the pointer,
  resize the sidebar, drag the conversation scrollbar, select and copy wrapped
  transcript text, activate code-copy controls and links, operate list panels,
  and expand any foldable conversation card from its full rendered area.
- Add a modal inline-image viewer with zoom, pan, reset, and protocol-aware
  caching. Kitty terminals upload one bounded PNG stream and update one cropped
  native placement while zooming or panning; pointer events and image work are
  coalesced so they do not starve keyboard input or model events.
- Render supported Mermaid flowcharts and mind maps directly in the terminal,
  with readable fallbacks for layouts that do not route reliably in character
  cells. Convert common inline, display, and fenced LaTeX-like math notation to
  terminal-friendly Unicode symbols and linear fractions.
- Improve command and background-task lifecycle handling around timeout,
  cancellation, process-tree cleanup, interactive terminals, and foreground
  commands moved into the task manager, avoiding stale registrations and races
  that could terminate an already-promoted task.
- Make active feedback calmer and cheaper: coalesce TUI pointer motion, preserve
  the 120 ms hover transition, animate complete pending tool and tool-group
  titles in one shared phase, and limit status-bar breathing to the activity icon
  so labels and elapsed time remain stable.
- Make session filesystem approvals operation-scoped and explicit. Existing
  directory approvals cover descendants, file approvals remain exact, stale
  sandbox approvals cannot tighten a newer mode, and approved paths are checked
  again before storage and child-policy propagation. Sandboxed child writes
  require overlapping recursive read and write approvals rather than silently
  widening write-only access.
- Tolerate brief cross-process memory-lock handoffs without failing ordinary
  recall and management operations, while keeping long-running Dream lock
  contention bounded and explicit.
- Expand regression coverage across pointer routing, selection, image protocols,
  process ownership, security grants, theme resolution, tool animation, memory
  locking, and responsive welcome rendering; refresh the user and architecture
  documentation.

Upgrade note: `request_permission` filesystem elevation now accepts only `read`
and `write`; executable access remains configurable through security policy but
cannot be granted interactively. An explicit session approval overrides a
matching configured deny for its approved operation and scope. Exact-file grants
apply to built-in path tools but cannot be represented safely in the native
subprocess sandbox, and filesystem grants do not constrain commands when process
sandboxing is off.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.27...v0.2.28

---

### programmer v0.2.27

- Give headless `programmer run` and `programmer init` stable exit codes:
  0 success, 1 runtime error, 2 usage error, 3 `--check` failed, 4 timeout,
  5 `--max-steps` reached, 10 input required, 130 interrupted.
- Add per-run security overrides that are never written back to the
  configuration: `--security-profile`, `--sandbox restricted|network|off`,
  `--allow-read`, `--allow-write`, `--deny-read`, `--deny-env` and
  `--no-protect-file-changes`. They are also accepted by `diagnostics` and the
  MCP server commands.
- Add run options: `--config` (loaded read-only), `--append-prompt` and
  `--append-prompt-file`, `--image`, `--vision`/`--no-vision`, `--no-memory`,
  `--mcp`/`--no-mcp`, `--allowed-tools`/`--disallowed-tools`,
  `--coauthor`/`--no-coauthor` and `--soul-file`. JSON and JSONL results now
  include `stop_reason`, `work_mode`, `security`, `steps`, `tool_calls`,
  `duration_ms`, `session_id` and `compactions`; JSONL adds `start`,
  `compaction` and `input_required` events. `schema_version` stays 1.
- Save and continue headless sessions with `--save-session`,
  `--resume <UUID>`, `--continue`, `--fork` and `--no-save`. Headless runs
  hold the same session lock as the TUI, so one session cannot be driven
  twice at once.
- Compact context during long headless runs, with `--compact-tokens`,
  `--mandatory-compact-tokens` and `--no-compact` overrides. The TUI's
  compaction logic moved to a shared module without behavior changes.
- Suspend instead of failing when a run needs a person: manual approvals,
  classifier Ask verdicts, `ask_user`, sandbox permission requests and plan
  review save the session and exit with code 10. The result carries a
  `pending` object with the question, options and a ready-to-copy
  `resume_command`; continue with `--resume <UUID> --answer <ANSWER>` (or
  `--answer-file`, optionally checked with `--answer-id`) from the original
  workspace. `--work-mode manual` suspends automatically; other modes need
  `--suspend`.
- Add unit and binary regressions for exit codes, overrides that leave the
  configuration untouched, sessions, compaction and suspension; update the
  headless documentation.

Upgrade note: scripts that treated any non-zero exit as one failure keep
working, but usage errors now exit 2, timeouts 4 and step limits 5 instead
of 1. A headless `--work-mode manual` run now exits 10 at the first approval
instead of denying the tool call.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.26...v0.2.27

---

### programmer v0.2.26

- Connect the configured `mcp_servers` in headless `programmer run` and
  `programmer init`, so the agent and its sub-agents get the same
  `mcp__<server>__<tool>` tools as the TUI. Previously headless runs started no
  MCP servers. Servers start after the work mode and classifier are validated;
  one that fails is skipped with a warning on stderr and the run continues.
- Connect MCP servers concurrently in both the TUI and headless runs. A slow or
  hung server now costs only its own handshake timeout instead of delaying every
  server configured after it. Startup errors keep configuration order, while
  connection status updates arrive in completion order.
- Share turn assembly between the TUI, headless runs, and sub-agents: one module
  installs the common tool providers, resolves the approval policy once for a
  parent and its children, and applies the same memory-model gate everywhere.
- Add regressions for shared assembly, the memory and classifier gates, headless
  MCP startup with a failing server, and concurrent startup past a hung server;
  update usage and architecture documentation.

Upgrade note: headless runs with `mcp_servers` configured now spend time
starting those servers before the first turn, and that time counts against
`--timeout`.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.25...v0.2.26

---

### programmer v0.2.25

- Fix compaction during long, tool-heavy turns: mandatory safe-point compaction
  includes completed work from the active turn, keeps tool calls paired with
  their outputs, and advances the summary boundary as new history accumulates.
- Stop repeatedly compacting summary-only history and correct full-history token
  estimates so differences between chat and compact providers do not invent a
  retained context tail. Refresh usage at safe points and start the soft-limit
  cooldown after successful mandatory compaction.
- Make background compaction and its provider retry cancellable with Esc. Ignore
  late results and pause queued input after cancellation instead of immediately
  restarting manual or automatic compaction.
- Improve Dream planning diagnostics with categorized HTTP failures and bounded
  cause chains, removing request URLs from transport errors to avoid exposing
  URL credentials. Preserve pending input when planning fails.
- Add release safeguards: exclude local drafts and runtime files, require green
  CI on the exact release commit, pin builds to the validated SHA, and verify
  complete release notes and all ten uploaded archives before public publication.
- Expand regression coverage for long-turn compaction, cancellation, historical
  summary placement, Dream failures, and release policy; update documentation.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.24...v0.2.25

---

### programmer v0.2.24

Includes the ownership and argument-generation changes listed below for the
withheld v0.2.23 draft, plus:

- Fix Windows PTY termination by owning a duplicate process handle and correctly
  interpreting Win32 termination results; tolerate only confirmed process exit,
  while preserving genuine termination errors.
- Add Windows regressions for independent handle ownership, repeated termination,
  already-exited children, and invalid handles. Keep the PTY shutdown regression.
- Allow the large (8 MiB) synthetic SSE regression sufficient time on loaded hosts.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.22...v0.2.24

---

### programmer v0.2.23 (withheld draft)

- Separate UI, execution-loop, and session ownership; preserve interrupted
  responses and isolate task, agent, todo, and checkpoint state across sessions.
- Seal, cancel, and join session work before replacement or shutdown; retain
  retryable state on close/save failures without stranding queued input.
- Keep in-flight MCP connection snapshots valid during reload and reject stale
  provider refresh results, including outdated errors and notification counts.
- Recover delegated task text from durable identity-checked evidence and return
  Started status to the source without inferring completion or persisting consent.
- Return full Todo IDs and distinguish cancelled approvals from classifier denials.
- Stop runaway tool-argument generation before execution, return sanitized paired
  tool failures through the normal agent loop, and bound consecutive failures.
- Expand protocol, lifecycle, shutdown, persistence, and local MCP regressions;
  document actual TUI/process boundary acceptance and current ownership diagrams.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.22...v0.2.23

---

### programmer v0.2.22

- Add browsable Dream audits with source excerpts, inline before/after changes,
  conflict-checked whole-run rollback, and explicit interrupted-transaction recovery.
- Add a read-only session relationship graph and event timeline with persistent
  ancestor selection, padded rows, keyboard/mouse navigation, and narrow layouts.
- Keep Dream preview responsive and cancellable without consuming queued inputs;
  distinguish abandoned generation records from unconfirmed activity without
  rewriting audits, and show readable relative times in Dream status.
- Cache Dream detail layouts, render only visible content, and share conversation
  Markdown and code-block styling for source excerpts.
- Centralize ready-work dispatch so cancellation and compaction cannot strand
  queued input, while preserving draft, approval, and mandatory-compaction gates.
- Show mandatory compaction waits instead of stale Running tools status, group
  consecutive tools starting at two calls, and restore accepted input suggestions
  when the draft is deleted.
- Expand lifecycle, rendering, rollback, scheduling, and input regression coverage
  and update usage and architecture documentation.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.21...v0.2.22

---

### programmer v0.2.21

- Make operation ownership explicit and preserve queued requests until cancellation
  finishes, without bypassing drafts, approvals, or peer consent.
- Show the last observed execution stage while cancelling, and interrupt pending
  hooks and memory-association waits promptly.
- Publish explicit diagnostics results to the sidebar from the same snapshot,
  rejecting stale updates and retaining known findings after incomplete checks.
- Preserve session files on load failures and keep unsaved changes after save
  failures, without automatic idle retries.
- Isolate task managers per runtime and strengthen runner/tool boundaries with
  typed operation identifiers and narrow question handlers.
- Add lifecycle, persistence, task isolation, diagnostics, and cancellation
  regression coverage and update architecture documentation.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.20...v0.2.21

---

### programmer v0.2.20

- Preserve raw Responses API reasoning from `reasoning_text.done` events without
  preceding deltas and from reasoning `content_part.done` events.
- Add synthetic SSE regressions for mixed raw/summary reasoning, done-only
  streams, dual-field serialization, invalid targets, and malformed events.
- Add race-safe cancellation for peer delegations that have not started, with
  durable source checks, terminal cancelled lifecycle records, and consent cleanup.
- Let lightweight peer answers use the provider's normal output-token default
  instead of imposing a 2,048-token cap.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.19...v0.2.20

---

### programmer v0.2.19

- Add cross-session search, questions, and durable delegation with local consent,
  explicit lifecycle records, and an in-panel model picker. Offline inquiries
  use a tool-free snapshot; delegated work never starts a target automatically.
- Keep queued work eligible after Escape cancels the active request, without
  overwriting drafts or bypassing approvals and peer consent.
- Align transcript padding and user gutters, improve peer message rendering,
  and fold token usage and injected-memory details into expandable rows.
- Select relevant memories with a strict JSON schema restricted to candidate IDs.
- Retry failed automatic compaction once, show its active state, and retain
  queued input when mandatory compaction remains blocked.
- Include collaboration and usage design previews and behavioral regressions.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.18...v0.2.19

---

### programmer v0.2.18

- Remove keyword filtering from memory candidates and increase the default global
  candidate limit from 3 to 30. The memory model selects up to five relevant entries.
- Exclude memories already added or recalled in live context before applying
  candidate limits. Compacted-away records become eligible again; retained turns
  still count. Apply context tracking to interactive, headless, and child agents.
- Show unavailable or incomplete token accounting when responses omit usage or
  report all-zero counts, preserving the last positive context count.
- Allow exact filesystem permission requests while the process sandbox is off,
  including on Windows. Filesystem restrictions and user approval still apply.
- Render sequential `edit_file` batches as individual multiline diffs instead of
  displaying escaped JSON.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.17...v0.2.18

---

### programmer v0.2.17

- Add persistent `/theme auto|light|dark` with startup terminal background detection,
  a complete light palette, matching welcome border, and light completion selection.
- Open inline HTTP(S) Markdown links and the welcome card's project GitHub link
  in the default browser; dragging text never activates a link.
- Add `edit_file` `replace_all` and sequential `edits` batches. Validate the entire
  batch before writing, preserving the file when any edit fails.
- Include the reviewed light-theme preview and update usage documentation.

Auto theme detection falls back to dark when unavailable and uses the startup
result, not live terminal theme notifications. Markdown link activation is
conservative: unsupported or ambiguous destinations remain inert.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.16...v0.2.17

---

# programmer v0.2.16

v0.2.16 adds background memory consolidation, session-level vision controls,
and richer, more compatible tool integrations.

## Highlights

- Add Dream background consolidation for completed interactive and headless
  sessions, with conservative automatic additions and auditable preview/apply
  workflows for broader memory changes.
- Add `/vision on|off [session|global]` and a persisted default for controlling
  image input without discarding stored images.
- Preserve image content returned by MCP tools as multimodal model input instead
  of flattening it to text.
- Generate built-in tool parameter schemas from their Rust argument types and
  centralize slash-command metadata to keep parsing, help, and completion in
  sync.

## Safety and reliability

- Keep Dream unavailable to model-invoked memory tools, reject transcripts that
  appear to contain credentials, serialize cross-process consolidation, and
  retain queued work after cancellation or provider failures.
- Respect MCP read-only annotations when deciding whether a tool needs approval,
  while conservatively classifying tools without an explicit hint.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.15...v0.2.16

---

# programmer v0.2.15

v0.2.15 improves session continuity, streaming responsiveness, and robustness
against malformed provider data.

## Highlights

- Persist completed sub-agent entries across session resumes and preserve
  rewind checkpoints when a conversation is forked.
- Separate high-rate streaming redraws from lower-rate status housekeeping for
  smoother output without unnecessary idle refreshes.
- Improve provider startup and model-management error handling, Unicode-safe UI
  truncation and highlighting, and live Markdown rendering behavior.

## Fixes

- Bound provider-controlled output and reasoning-part indices to prevent
  malformed streaming events from causing excessive memory allocation.
- Saturate oversized file offsets and limits instead of overflowing.
- Continue auto-scrolling a mouse text selection while the pointer rests at
  the top or bottom edge, without requiring horizontal movement.
- Normalize malformed LSP positions and harden several session and UI edge
  cases.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.14...v0.2.15

---

# programmer v0.2.4

v0.2.4 focuses on streaming rendering performance and dependency updates.

## Highlights

- Render streaming Markdown off the UI thread: long assistant responses no
  longer block input handling or redraws while tokens arrive.
- Virtualize and cache conversation panel layout work so long conversations
  scroll and render smoothly.
- Optimize streaming Markdown rendering for fewer intermediate re-parses.

## Dependencies

- Bumped async-openai from 0.41.1 to 0.41.3.
- Bumped serde from 1.0.228 to 1.0.229.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.3...v0.2.4

---

# programmer v0.2.2

v0.2.2 adds recoverable conversation navigation, automatic context management,
and in-app diagnostics configuration.

## Highlights

- Added `/rewind` checkpoints with independent code/conversation restore modes
  and conversation forking that preserves the source session.
- Restored an unsent prompt to the input editor when a request is cancelled
  before the model begins responding.
- Added manual and automatic context compaction with configurable global and
  session-level models, token thresholds, and recent-turn retention.
- Added `/diagnostics manage` and `/diagnostics update` for editing and
  refreshing diagnostics without leaving the TUI.
- Added global classifier and compaction model controls to provider management,
  plus model search and modal keyboard-routing fixes.
- Made `classifier_top_logprobs` a single global setting; `/classifier
  logprobs` now updates and persists that value directly.

## Fixes

- Fixed Escape in management panels cancelling the active conversation.
- Fixed provider model filtering swallowing characters used by Vim-style
  navigation and improved model-list colors and refresh feedback.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.2.1...v0.2.2

---

# programmer v0.2.1

v0.2.1 makes the Auto-mode classifier compatible with providers that impose a
smaller `top_logprobs` limit than OpenAI.

## Fixes

- Added the persisted `classifier_top_logprobs` setting with validation for the
  Responses API range of 0–20.
- Added `/classifier logprobs <0-20>` to inspect and change the setting without
  editing `config.toml` manually.
- Passed the configured value through TUI, headless, child-agent, and MCP
  classifier paths.
- Documented that Qwen endpoints accept at most 5 top logprobs.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.1.1...v0.2.1

---

# programmer v0.2.0

v0.2.0 is the largest Programmer release so far. It turns the original coding
TUI into a multi-provider agent environment with native safety controls,
diagnostics, MCP and skill extensibility, background terminals, sub-agents, and
headless automation.

## Highlights

### Safer autonomy

- Added Manual, Auto, Plan, and optional YOLO work modes.
- Added an LLM-based Auto-mode classifier with retries and a reasoned fallback.
- Added configurable file access rules, stale-edit protection, named security
  profiles, and scoped permission requests.
- Added native process sandboxing on supported Unix platforms for commands,
  tasks, diagnostics, LSP servers, and stdio MCP servers.

### A complete agent workspace

- Added automatic post-edit diagnostics, lint severity, persistent LSP support,
  diagnostic references, and model-free `programmer diagnostics` checks.
- Added background tasks, live command output, interactive PTYs, terminal
  viewing, command promotion, and completion notifications.
- Added in-process sub-agents with independent conversations, concurrency and
  cancellation controls, permission forwarding, and sidebar status.
- Added session-scoped todos and a persistent right-hand sidebar for providers,
  MCP servers, skills, agents, tasks, todos, and diagnostics.

### MCP and skills

- Added stdio and HTTP MCP clients with progress reporting, management UI, and
  read-only tool metadata support.
- Added `programmer mcp stdio` and `programmer mcp http` to expose Programmer's
  own tools to other agents; HTTP mode includes an interactive approval console.
- Added built-in, shared, global, and project-local skills. Skills are enabled
  by default and loaded on demand.
- Added built-in `programmer-guide`, `initialize-project`, and
  `update-programmer-md` skills. `/init` and headless initialization now share
  the same skill-driven workflow.

### TUI and multimodal improvements

- Added image references, clipboard image paste, `read_image`, and terminal
  graphics rendering with graceful fallback.
- Added provider management, model browsing and refresh, thinking-level control,
  per-turn usage, session management, tab completion, and incremental search.
- Added context-aware tool grouping, absorbed streaming thoughts, reasoning
  summaries, compacting status, and clearer tool, usage, info, and error rows.
- Added `/compact [provider/model]`, native terminal selection mode, a jump-to-
  bottom indicator, and scroll preservation when a response completes.
- Improved cancellation, including reliable Escape handling and a two-step
  exit guard.

### Automation and distribution

- Added a shared turn engine used by both the TUI and headless operation.
- Added `programmer run`, `programmer init`, and `programmer diagnostics` with
  text, JSON, and JSONL output, model and classifier selection, work-mode and
  thinking controls, timeouts, step limits, and final diagnostic checks.
- Added macOS/Linux and Windows installers for prebuilt GitHub Release assets.
- Added `programmer upgrade`, update notifications, and `programmer uninstall`.

## Upgrade notes

- Existing single-provider configuration is migrated to the multi-provider
  format automatically.
- Existing security settings are migrated into the default named security
  profile.
- Process sandboxing is enabled by default on supported Unix platforms. If a
  command needs additional filesystem access, configure it through
  `/permission manage` or a named security profile.
- Auto mode works best with a non-reasoning classifier model. Configure one with
  `/classifier provider/model` or `classifier_model` in `config.toml`.

## Install

macOS or Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/huangdihd/programmer/main/scripts/install.sh | sh
```

Windows PowerShell:

```powershell
Invoke-WebRequest `
  -Uri "https://raw.githubusercontent.com/huangdihd/programmer/main/scripts/install.ps1" `
  -OutFile "install.ps1"
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

Prebuilt binaries are published for x86_64 and ARM64 macOS; x86_64, ARM64, and
x86 Windows; and x86_64, ARM64, ARMv7, RISC-V 64, and i686 Linux.

**Full changelog:** https://github.com/huangdihd/programmer/compare/v0.1.1...v0.2.0
