# PROGRAMMER.md — project map for the coding agent

## Release safeguards

- Follow `scripts/RELEASING.md`. Require explicit approval for the current release scope; stage explicit paths, never `git add -A`. Keep local drafts and runtime artifacts out of commits.
- Wait for every CI job on the exact release commit to succeed and review a complete, self-contained version section in `RELEASE_NOTES.md` before publishing. Do not move published tags.
- Release automation must pin the validated SHA, verify notes and all ten artifacts in a draft, and recheck CI before publication. Test policy scripts with `python3 -m unittest discover -s scripts -p 'test_release*.py' -v`.

## Headless execution

- `src/cli.rs` defines shared `SecurityArgs`; `src/headless_security.rs` resolves invocation-only profile/sandbox/path overrides without saving configuration. Direct write grants and read denials include both the path and its descendants.
- `src/headless.rs` owns stable outcome codes (0/1/2/3/4/5/10 input required/130), partial assistant output, and version-1 JSON/JSONL metadata. `src/main.rs` maps outcomes to process exits; TUI policy is unchanged.
- Debug builds accept `PROGRAMMER_TEST_CONFIG_DIR` to isolate `load_config` and session storage in binary integration tests. Release builds ignore it.
- Headless `--config` uses `load_config_from` with in-memory migration but no writes, retaining environment overrides. Agent overrides are applied only to the loaded in-memory config; filtered MCP connections and disabled memory propagate to child agents.
- `src/runner/filter.rs` selects tools after provider assembly and gates execution; child runners inherit the same filter. Runner metrics retain response/tool-call counts on early termination; headless JSON results add `steps`, `tool_calls`, and `duration_ms` without changing schema version 1.
- Headless run inputs support ordered Developer additions (all text flags, then files) and shared TUI image encoding/attachment limits. `--no-memory` also suppresses Dream queueing.

- `src/headless_session.rs` adapts ordinary `SessionManager` snapshots and lifetime locks for `run --save-session/--resume/--continue/--fork/--no-save`. Resume inherits unspecified model, thinking, mode and vision; saves occur after turns and on early stops, with tool-output pairing repaired. Writable sessions use their UUID for Dream and output `session_id`; read-only runs report null. Lock metadata retains a PID first line and adds an advisory process type.

- `src/compaction.rs` shares no-tools summary request/stream handling between TUI and headless. `src/headless_compaction.rs` synchronously compacts at runner safe points, with a four-response automatic-attempt cooldown and mandatory bypass (including completed active-turn work). Mandatory errors propagate through `RunnerError::Compaction`; retained history uses ordinary `Conversation::apply_compaction_at` boundaries. CLI thresholds are invocation-only; JSONL emits compaction phases and results count successful compactions. Child agents do not compact.

- `run --suspend` (implicit in manual mode) persists `headless_pending` in ordinary session snapshots. `src/runner/suspension.rs` owns sequential batch checkpoints and `run_turn_from`; completed outputs are committed once and pending calls never receive synthetic cancellation outputs on headless save. `src/headless_pending.rs` provides the output/persistence envelope, and `src/headless_interaction.rs` validates plan answers. `--answer`/`--answer-file` and optional `--answer-id` resume without a new user turn. TUI API conversion safely pairs unmatched calls but does not answer headless pending interactions; child agents and MCP retain their existing approval behavior.

- `src/headless_peers.rs` polls peer questions during saved headless runs; transient/read-only runs have no presence or peer tool. `src/peers/inbox.rs` shares exact TUI follow-up text and Exchange readiness. Normal main-task completion permits at most 3 follow-up rounds before diagnostics, within the run timeout; result/text retain the main response and `peer_follow_up_rounds` counts rounds started. Failures/suspension and excess rounds leave durable Exchanges. Delegations and Status envelopes remain untouched. Online questions run in independent tasks. Shutdown releases presence before a concurrent offline drain with one 90-second total budget. Per-question file locks serialize receivers with asker withdrawal: when presence disappears, successfully withdrawn questions fall back to the saved-session lock and offline answer path; already claimed questions wait for delivery. Debug CLI tests isolate peer storage using PROGRAMMER_TEST_CONFIG_DIR.

## ACP execution

- `programmer acp` uses the official `agent-client-protocol` crate (v1 schema). `src/acp/mod.rs` owns dispatch, per-session prompt/cancel state and shutdown; `runtime.rs` wraps one session; `surface.rs` maps `RunnerEvent`s and tool lifecycle hooks to `session/update`; `status.rs` owns the `_programmer/status` extension notification; `input.rs` converts prompt content blocks. Nothing on the ACP path may print to stdout.
- Sessions are built from `src/runner/runtime_assembly.rs`, the same assembly `programmer run` uses (memory, compaction, agents/team, peers, tasks). The session workspace is passed explicitly (security handle, `Conversation::new_in`, `MemoryManager::for_workspace`, `SkillRegistry::load_for_workspace`, session `create_in`); process-cwd entry points remain only as thin wrappers for the TUI and CLI. Keep it that way: one ACP process serves several workspaces, so new turn-reachable code must not read `std::env::current_dir`.
- MCP connection and model discovery run in the background. `TurnRunner::run_turn_with_boundary` takes a fresh tool registry snapshot before each model request (never mid-batch), which is how MCP tools join mid-turn. Other surfaces use `run_turn` and the fixed registry.
- Tool lifecycle (`tool_pending`/`tool_started`/`tool_finished`) and file diffs (`tools::FILE_DIFFS` task-local, filled by edit/write tools) are optional `AgentSurface` hooks; only ACP observes them.
- Completions arriving while idle go out as status immediately and are injected at the next prompt; mid-turn completions are injected once at the next step boundary. A non-cancel turn error reaps sub-agents with `AgentManager::cancel_and_reap` (admission stays open). Dream is queued on `session/close` or stdin EOF.
- Tests: `tests.rs` drives the wire in memory with fake Responses providers; `isolation_tests.rs` checks two workspaces in one process; `background_tests.rs` and `completion_tests.rs` cover MCP joining and completion notices.

## TUI session persistence

- `src/app/session.rs` submits ordinary saves to a per-session background writer. UI capture records history length and mutation version without cloning items. The worker copies the captured prefix under one short conversation lock per item; an in-place mutation invalidates the attempt and schedules a fresh capture. Archive loading, JSON serialization and atomic replacement run without the conversation lock. Changes during a write coalesce into the next idle capture; revision checks prevent an old completion from clearing newer dirty state. Failed writes wait for a new change or explicit save.
- `persist_session` and `save_session_checked` drain the outstanding writer before a final synchronous snapshot (shutdown, `/new`, durable fork paths). Deletion also drains the writer before removing the archive. Ctrl+Z promotes a command to a background task; it is not a TUI process-suspend path. Tests inspecting async-save results must explicitly collect completion, not assume submission means durability.
- The ignored `benchmark_large_session_save` uses roughly 20MB of paired tool output/history, including a 450KB output, and reports synchronous persistence, asynchronous submission, metadata capture and idle submission scaling (2000/8000 items), checkpoint/baseline submission, request input construction/serialization and test-only stage timings within no-provider `send_message`. It does not measure a live provider round trip or a large checkpoint manifest. Runner request construction uses an owned prefix snapshot, copied under one lock per item; conversion runs outside the lock. This bounds lock scope but not worst-case item size. Input history and other session metadata are still cloned on submission. Idle ticks while a writer is active must not advance persistence revisions.

- `src/session/metadata.rs` caches listing fields and `headless_pending` in disposable `.meta` sidecars, validated against archive length and modification time. Missing/stale caches fall back to metadata-only deserialization and are rebuilt; saves refresh them and deletes remove them. `finish_snapshot` shares this reader. Legacy scans still read archive bytes, but the resume picker displays `Loading sessions…` while a worker loads them. During loading, Esc or Ctrl+C restores the terminal and exits without joining the loader; other input is consumed and ignored.
- Session graph refresh runs on a background worker; UI ticks only poll completion, reject superseded generations, and defer both application and new loads while confirming.
- Runner classification (including suspended batches) and memory association use the same per-item snapshot as request construction; history traversal and formatting happen outside the shared conversation lock. Snapshot capture rechecks the mutation version after the last item as well as before each copy. `benchmark_context_snapshot_locks` compares approximately 20MB of classifier/association context and reports one-item clone lock scope; large individual items remain an unbounded case.

## Interruption outcomes

- `src/tool_outcome.rs` centralizes model-visible interruption reasons; runner pairing distinguishes unstarted calls from executing calls and stream/API failures from user cancellation.
- Foreground `command` futures must finish their own process-tree cleanup on cancellation (including suspendable headless execution); do not race them with a dropping outer cancellation future. Background tasks and child agents survive parent-turn Esc.
- TUI cancellation metadata is appended as a persisted, explicitly runtime-authored `Meta` only after `TurnFinished`, after tool outputs and before queued user input. Restoring the original draft does not append this note or start another request.

## Model-visible runtime feedback

- `Conversation` sends `Meta` with runtime authorship and its label, except `/init` instructions explicitly attributed to the user's command; existing runtime prefixes are not duplicated. Compaction retains archived items for `conversation_history` but tells the model to re-read files before editing.
- Successful edit batches report replacement counts; failed in-memory batches leave the file unchanged. Post-edit diagnostics always report their outcome for an edited batch, including unavailable, cancelled, or superseded checks, and attach to the last successful edit rather than a failed call.
- Rewind, restored workers, peer delegation status, and stopped headless runs use persisted runtime notes. Peer status notes contain status and identifiers, never the peer's free-form body.

## Overview

**programmer** is a terminal-based AI coding agent TUI written in Rust. It
connects to OpenAI-compatible APIs (Responses API), streams responses, and
gives the model local tools including `command`, `read_file`, `write_file`,
`edit_file`, `grep`, `blob`, `ask_user`, `configure_diagnostics`, `fetch`,
`task`, `todo`, `memory`, `conversation_history`, and `agent`,
plus MCP-bridged external tools. The TUI is built with Ratatui and crossterm.
The binary is a single crate at the repo root.

Key features beyond the chat loop:
- **Sidebar pages**: Ctrl+B retains its show/hide behavior. Status shows session/model, operational sections, integration attention items and management shortcuts instead of full provider/skill/MCP lists. Details follows the latest user turn by default; clicking a transcript usage or recalled-memory row also selects its turn without replacing disclosure behavior. `latest` resumes following. `sidebar/turns.rs` derives memory snapshots, recorded approvals, system events, memory writes and usage from conversation entries; pre-user entries belong to no turn.
- **Transcript detail visibility**: recalled-memory injections have an in-place collapsible row (`messages/recall_message.rs`); other developer inputs remain hidden. Ctrl+O toggles `app.ui.conversation_panel.expand_all`, a view-only override for historical and live foldable items/groups that preserves individual expansion choices. Modal routing matches Ctrl+B; terminal-pane Ctrl+O retains input-grab behavior.
- **Collapsible usage**: each response defaults to `▸ total tokens(cached% cached) · N memories`; click the header to inspect color-coded token details and the turn's injected memory snapshots from the transcript (never the current memory store). Missing historical snapshots are explicitly unavailable; detail rows do not toggle the disclosure.
- **Sub-agent scopes**: `agents/` owns spawn/continue/configure settings, private child task tables, persistence, and parent-directed permission waits. `security/scope.rs` compiles optional read/write scopes; child `SecurityManager` views consult the live parent handle on each check and never grant permissions themselves. Configure changes file checks immediately and tool filters at step boundaries; scope widening is allowed with running child tasks, while tightening is rejected with their task IDs until they are killed. Existing processes retain their launch-time sandbox, including when the parent's own policy tightens; neither parent nor child processes are retroactively reconfigured. `request_permission` in a child uses the team parent-reply lifecycle and rechecks actual permission afterward; no child user-approval dialog. Secure grep/blob, diagnostics/LSP, task cwd, and output archives use caller security. Sandboxed general globs/exact files fail closed; directory scopes work. Sandbox-off shell access and external MCP services are not confined by direct-file checks: narrowed children omit MCP tools by default; explicit tool names/patterns can retain them with a warning. Parent project memory location is unchanged. Each `Conversation` snapshots its system environment at creation/spawn; continuing into a different workspace changes tool paths immediately, but preserves the system `Working directory` until successful compaction. A runtime note identifies the new authoritative workspace.
- **Multi-provider**: add/edit/delete/switch API backends at runtime.
- **Multi-session**: UUID-keyed JSON persistence in `~/.config/programmer/sessions/`, with per-session OS locks and an interactive fork-or-exit conflict flow.
- **Cross-session collaboration**: TUI and writable saved headless `peer_session` tool (`list`, `search`, `ask`, `delegate`, `cancel`), with paginated local literal search over saved messages/summaries including pre-compaction history (excluding tool payloads/reasoning), implemented in `src/peers/` with App scheduling in `src/app/peers.rs`. `cancel` requires the target session and returned delegation ID, removes only not-yet-started work, and dismisses an already-open consent prompt; it cannot stop running work. UI-only persisted `PeerExchange` items render one purple collapsed row updated in place from question to answer, separate from API-visible untrusted developer wrappers. UI-only `PeerDelegation` records similarly upsert by original delegation ID with typed Pending/AcceptedQueued/Started/Rejected/Cancelled observations; their task-first purple header and status explanation expand to source/full task. These records persist and support conversation_history but never enter API/classifier context. Durable inbox consent is local-only: reopening resets the display to Pending and asks again. Strict accepted/rejected/started/cancelled wire statuses recover task text only from durable delegation history or a pending envelope matching the original ID and both endpoints; unmatched notices remain informational. Targets send Started back to the source after starting, without inferring completion or granting consent from statuses. Peer consent uses a bounded bottom `QuestionPanel::delegation` (default No, horizontal choices, D disclosure and page scrolling; M opens a searchable live `/model` catalog using `CompletionPopup`, returns without consent, and silently switches the current session through the shared settings path. Esc closes only the picker; rejection retains the model. Existing runners own model snapshots; persistence uses the normal dirty/idle boundary). Questions use a single tool-free context snapshot response, including offline sessions; online targets queue an additional full agent turn. Delegation requires local Yes/No, supports new workspace sessions with a resume command, and never spawns a target automatically. Durable local inboxes and separate running-session presence locks distinguish open sessions from temporary inquiry workers. Discovery exposes `online` (null plus `online_error` on check failure); answer requests expose `target_online` and `source_online`, and ask results/history retain answer-time `target_online` (legacy envelopes default to unknown). Online replies explain the single tool-capable follow-up; its input refreshes source presence and states that the lightweight answer was already delivered. Offline replies promise no follow-up. The App schedules housekeeping ticks from startup even while idle so incoming delegations do not depend on a user turn. Drafts, approvals, and explicit Stop block peer auto-execution; clarification/completion uses `ask`, not a separate team/thread API.
- **Activity viewer**: `/session graph` projects durable peer observations (`src/peers/graph.rs`, `peer-inboxes/.history/`) plus available legacy UI messages into a read-only, re-centerable relationship graph/timeline. `ask.related_delegation_id` is explicit metadata, never completion/permission. `src/app/activity.rs` adapts task-first records and separate provenance to `src/ui/components/activity_panel.rs` and its `graph.rs`/`dream.rs` children. Dream uses two-line runs with typed status, compact changes, adjacent same-reason failure grouping, and inline raw-error (`e`), sessions (`s`), and plan (`m`) disclosure. `src/app/activity/dream.rs` owns pure reason/change/group interpretations; search caches only status/reason/upstream-message/title/run-ID matches and excludes full plans and transcripts. Undo previews use memory titles and opt-in field diffs (`d`); conflicts still block the whole operation. Queue summaries use a read-only full-workspace snapshot, and temporary notices expire after 2.5 seconds;  source Markdown shares the conversation renderer/code-block hooks with copy controls suppressed. Its selected detail layout caches width/disclosure/content state, retains unchanged refreshes, and uses prefix row offsets to paint only visible logical lines; Enter/Esc descend/ascend timeline → details, with mouse navigation and full-width narrow details. Both viewers retain full-row selection backgrounds independent of focus; only Graph retains vertical row padding. Graph focus is sessions → selected peer's events → details (Enter descends, Esc ascends, Tab/BackTab cycle); peers aggregate by full ID with an explicit unknown-route group. Per-peer selection and detail scroll survive refresh, mouse hits are local to rendered regions, and `m` discloses full metadata. Narrow terminals read details full-width. Modal routing blocks queued execution and owns Esc/paste/mouse; Dream confirmation behavior remains separate.
- **Input suggestions**: after successful turns, a configurable model predicts the next user message as an accept-with-Right placeholder. Acceptance fills the draft without consuming the suggestion; deleting all draft text reveals it again. Submission/session reset still clears the old suggestion.
- **Rewind checkpoints**: prompt-level conversation checkpoints plus content-addressed snapshots for built-in file edits.
- **Context compaction**: manual and provider-usage-triggered background summaries with session overrides, a configurable post-auto-compaction turn cooldown (mandatory/manual compaction bypass it), immediate safe-boundary persistence for generated summaries, a parsed structured working-state snapshot, and read-only search/paging over exact pre-compaction items. The footer projects an active mandatory-compaction wait as Compacting rather than the runner's stale tool phase; cancellation and user-input waits retain precedence, and ordinary background compaction does not mask foreground tools. Background compaction owns a cancellation token shared by provider retries; Esc invalidates late results and pauses queued work until explicit retry, including when no foreground operation exists. Mandatory compaction at a suspended runner safe point includes completed work within the active turn, overriding recent-turn retention when necessary; ordinary concurrent background passes remain bounded before that turn. Do not repeatedly compact summary-only prefixes. A full-history safe-point replacement uses summary usage rather than retaining a phantom tail from cross-provider token subtraction.
- **Persistent memory**: inspectable global/project Markdown indexes and per-entry files, explicit management, automatic per-turn association where the dedicated memory model sees the recent conversation and candidates ranked by kind, confidence, and freshness without keyword filtering (default global/project caps 30/8), excluding memory IDs already added or recalled in live post-compaction context before applying candidate limits, Claude Code style time decay with per-kind half-lives and recall reinforcement, per-memory age plus a staleness caveat on injected memories older than a day, a non-blocking first-step prefetch with one cancellable later-step grace period, reasoning-disabled association requests with a named timeout budget and an informational line when association fails, reinforcing explicit recalls and age-tagged list/recall output, the same association for sub-agents (which get recalled memories but not the memory-mechanics system prompt), legacy JSON migration, and credential rejection.
- **Background consolidation (Dream)**: finished sessions are queued (user/assistant prose only). An in-process worker runs full automatic consolidation (`create`, `update`, `supersede`, `archive`) when either the queued-session threshold or per-scope `dream_min_memory_growth` (default 20) is reached; the interval threshold still gates both triggers. Growth compares each scope separately with its last successful consolidation baseline, with a global baseline shared across projects, and can trigger without pending transcripts. Safe retirement can rely on the existing manifest; explicit entries require a valid new replacement that supersedes them before retirement. Inferred creates are discarded. Creates deduplicate into updates against active same-scope entries on nonempty exact normalized name OR description equality (lowercase Unicode alphanumeric characters only); targets retired by the same plan are excluded. `/memory dream preview` and `/memory dream apply` remain optional manual controls; apply makes no second model call. Planning has a 16,384-token response budget and reports incomplete provider responses explicitly rather than accepting a partial plan. Manual preview runs in a spawned foreground operation, not inside the awaited UI command handler; `DreamPreviewFinished` releases the matching operation owner on success, failure or cancellation. Esc cancels planning and records a cancelled generation failure without consuming inputs. Planning errors preserve a bounded Display/source cause chain, classify HTTP transport failures, and strip request URLs before formatting; they never use full request/debug dumps. Passes hold one cross-process lock over the memory root, memory files are replaced atomically, and a cancelled, timed-out, or provider-less pass keeps its queue for the next attempt. Consolidation is user-only: `dream` is absent from the model's `memory` tool (a call naming it is refused) and `💭` is shown at the right edge of the title row while a background pass runs.
- **Dream history loading**: `src/app/activity/dream_loader.rs` owns one background load per open Dream panel, including queue reads and presentation building. Tick polls a channel without waiting; automatic loads wait at least two seconds after completion is observed. Explicit refresh invalidates older generations and queues an immediate successor if busy. Confirmation pauses application and scheduling. The panel-owned raw history cache keys files by path, modification time and length; pending journals and writer-lock status are re-evaluated, not cached. Closing drops the receiver and cache (an in-flight worker releases its cache on completion). SessionGraph remains synchronous.
- **Dream audit and rollback**: `/memory dream history [session]` displays persisted runs, excerpts, outcomes and before/after snapshots. `src/memory/dream/history.rs` owns whole-run conflict-checked rollback, linked independent rollback audits, and a recoverable cross-scope journal. Ordinary memory access shares the root writer lock and retries only brief lock-release handoffs; sustained contention still fails with an explicit busy error, while Dream acquisition itself remains nonblocking. History readers hold a nonblocking shared lock before loading records when available: unfinished Generating audits project to Interrupted only when no writer owns the root; otherwise Dream history labels the unfinished audit Running; the detail explanation retains the distinction between root-lock activity and per-run liveness. This does not rewrite audits; transaction validation uses raw history. Incomplete transactions fail closed until `/memory dream recover confirm` explicitly rolls forward in the originating workspace; rollback never requeues excerpts or resets recall counters. Legacy inputs alone cannot be rolled back.
- **Auto-mode classifier**: per-mode LLM classifier that approves/denies/defers tool calls.
- **MCP (Model Context Protocol)**: connect to external MCP servers (stdio + HTTP);
  their tools are advertised to the model as `mcp__<server>__<tool>`.
- **Skills**: user-authored `SKILL.md` files that inject prompt segments (Vercel Labs compatible).
- **Background tasks**: shell commands that run detached; shown in the sidebar.
- **Multi-agent**: up to three in-process child runners with independent conversations,
  parent-forwarded approvals, completion delivery, live sidebar inspection, a per-child
  sidebar row showing the running phase (tagged with the agent id so it never touches the
  main turn's status bar), and the same automatic memory association as the main session
  (child runners resolve the configured `memory_model` target rather than inheriting a
  resolved client, so a per-agent model override does not disable recall). `agent models`
  reports default/current models and provider counts; its optional `query` matches all
  whitespace-separated words case-insensitively and returns at most 50 sorted choices.
  `continue` resumes terminal children with their live conversation
  (restored snapshots contain results only). Child-only `team` supports direct text delivery
  and blocking parent questions; parent `agent reply` releases the wait. Team inboxes are
  process-local and volatile; delivered messages become runtime-authored conversation items
  at request boundaries after tool outputs. The sidebar reuses phase text for waiting status.
  Headless turns have no idle responder: pending questions fail explicitly when the parent
  turn ends.
- **Todo list**: per-session task tracking with a `todo` tool and a sidebar panel.
- **Diagnostics pipeline**: IDE-style error/warning feedback after edits (command + LSP backends).
- **Slash-commands**: `/init`, `/model`, `/mode`, `/skill`, `/mcp`, `/todo`, etc. with tab-completion.

## Tech stack

- **Language:** Rust (edition 2024, MSRV: latest stable)
- **Async runtime:** tokio (full features)
- **TUI:** ratatui 0.30.2 + ratatui-widgets 0.3.0 + crossterm 0.29.0
- **API client:** async-openai 0.41.1 (Responses API)
- **Config:** `config` crate (TOML file + env override with `Programmer` prefix)
- **Error handling:** color-eyre + thiserror
- **Serialization:** serde + serde_json + toml
- **Markdown rendering:** ratatui-markdown (forked, with syntax-highlight all langs)
- **HTTP:** reqwest 0.13.4 (rustls)
- **Misc:** uuid, regex, which, html2text, unicode-width

## Build / test / run

```sh
# Build
cargo build              # debug
cargo build --release    # release (LTO, stripped, opt-level=s)

# Run
cargo run

# Run with flags
cargo run -- --resume <uuid>      # resume a specific session
cargo run -- --resume             # session picker
cargo run -- --session            # session picker on startup
cargo run -- --providers          # provider manager on startup
cargo run -- -h                   # help

# Test
cargo test

# Check (fast, no codegen)
cargo check
```

The binary runs a fullscreen TUI. On exit it prints a resume hint:
`Session saved. Resume with: programmer --resume <uuid>`.

## App ownership refactor

- `App.ui: UiState` owns interaction and display components; `App.agent_loop: LoopState` owns turn scheduling, a complete pending `UserRequest`, execution phase, active runner snapshot and worker handles.
- `LoopState.session: SessionState` owns the shared `Conversation`, execution settings, authoritative todos, diagnostics (including LSP configuration), checkpoints, tasks and agents. `SessionSnapshot` is the serialized DTO, not a running session. Existing JSON fields remain compatible. Main loads `SessionSeed` after acquiring the session lock; `App::new` consumes that seed without re-reading storage.
- Todo panels emit add/toggle/delete intents; display snapshots never overwrite the whole authoritative list. Replacing a snapshot clamps selection. ConversationPanel only manages display state: domain writes go through Session/Conversation, followed by explicit scroll/cache notifications.
- Runner commits successful and interrupted responses. UI partial responses and aborted-stream cache handoffs are projections, never a second history writer. Cancelled function calls are filtered; preserved failed calls receive paired failure outputs. Runner's argument guard stops runaway tool-argument generation before forwarding the offending event or executing any call from that response. Unambiguous calls receive sanitized arguments and paired failures for normal model recovery; ambiguous identities fail the response. Three consecutive generation-limit failures stop the turn.
- `McpRuntime` is the stable reload owner; `McpManager` remains a connection-set snapshot retained by in-flight runners. ProviderManager owns model discovery statuses and per-provider refresh ownership: only the latest initiated refresh may update that provider's catalog/status; stale or duplicate completions are ignored. Discovery errors remain provider-keyed until acceptance, and refresh notifications count only accepted results. ActivityPage pairs ActivityBrowserState with its panel; Sidebar owns its last visible hit-test region.
- PeerInbox owns transport/presence/lightweight answering; Loop owns nonpersistent delegation authorization; UI owns queued questions. Durable inbox files survive session shutdown.
- Session shutdown closes task/agent admission, releases approvals, cancels and joins work (including the task event forwarder) before replacing session state. `/clear` rejects active turns and closes background work before resetting resources. Ordinary Esc only cancels the current turn and preserves queued successors. Errors are reported, not advertised as successful shutdown/save.
- Architecture prototypes, ownership diagrams, and boundary acceptance notes under `design-demos/architecture-*` and `app-loop-workbench*` are local-only materials, not distributed repository documentation. The explicitly ignored files are optional and must not be assumed present in a fresh checkout.

## Key directories

```
.programmer/                  # Per-project data
├── diagnostics.toml          #   Diagnostics checker profile
└── skills/<name>/SKILL.md    #   Project-specific agent skills

src/
├── main.rs                   # Entry: arg parsing, terminal init, config load, App::run
├── agents/                   # In-process sub-agent registry, runtime, and lifecycle
├── consts.rs                 # Tunable constants (output length, concurrency, tick rate, …)
├── prompts.rs                # Centralised system prompt + classifier instructions
├── cancel.rs                 # CancellationToken and typed foreground OperationId
├── clipboard.rs              # Copy-to-clipboard (OSC 52)
├── terminal.rs               # TerminalGuard: raw-mode enter/restore
│
├── app/                      # Application core
│   ├── mod.rs                #   App.ui / UiState presentation; App.agent_loop / LoopState runtime and SessionState ownership
│   │                        #   SessionState owns execution settings, todos, diagnostics, checkpoints, tasks and agents; explicit paths, no Deref
│   ├── lifecycle.rs          #   Foreground begin/cancel/finish transitions and stale-event ownership
│   ├── scheduling.rs         #   UserRequest text/images, StartupState + WorkSource pure startup policy
│   │                        #   events::handle_event centrally settles queued work after every event; no per-completion handoffs
│   │                        #   Local work precedes peer execution; drafts/approvals/mandatory waits block, idle notifications debounce 200ms
│   │                        #   Failed mandatory compaction blocks automatic retry until explicit resubmit/compact or history reset
│   ├── commands.rs           #   Slash-command dispatch (/:init, :model, :mode, :skills, :mcp, …)
│   ├── diagnostics.rs        #   Diagnostics snapshot + diff integration
│   ├── events/               #   Key + mouse event routing
│   │   ├── keys.rs
│   │   └── mouse.rs
│   ├── helpers.rs            #   Small utilities (drain approvals, mode transitions, …)
│   ├── session.rs            #   Session save/load hooks
│   └── surface.rs            #   TUI adapter for the shared runner's host interface
│
├── checkpoint.rs             # Per-session rewind manifests, blobs, conflict-safe restore
├── classifier/               # Auto-mode tool-call classification
│   ├── mod.rs                #   WorkMode enum, Verdict, Classifier trait
│   └── llm.rs                #   Light (logprob probe) + Full (reasoned) classifier calls
│
├── commands/                 # Slash-command parser + tab-completion engine
│   └── mod.rs
│
├── config/                   # Configuration
│   ├── mod.rs
│   └── programmer_config.rs  #   ProgrammerConfig, provider list, migration
│
├── diagnostics/              # Diagnostics pipeline (language-agnostic)
│   ├── mod.rs                #   Diagnostic type, diff()
│   ├── profile.rs            #   Profile TOML parsing (Checkers)
│   ├── parse.rs              #   Output parsers: rustc-json, tsc, gnu, regex
│   ├── runner.rs             #   Run checkers, collect diagnostics
│   └── lsp.rs                #   LSP-based checker (spawn + query over stdio)
│
├── memory/                   # Layered persistent memory store, freshness-weighted retrieval, and L1 session state
│   ├── mod.rs                #   Markdown store, retrieval, freshness, atomic writes
│   ├── dream.rs              #   Pending queue, background worker, consolidation plans, apply
│   └── dream/history.rs      #   Audits, semantic rollback, cross-scope journal/recovery
│
├── mcp/                      # Model Context Protocol integration
│   ├── mod.rs                #   McpManager: connect, discover tools, route calls
│   ├── types.rs              #   JSON-RPC types, McpTool, McpServerConfig, tool annotations
│   ├── client.rs             #   Stdio transport (spawn + JSON-RPC over stdin/stdout)
│   └── http_client.rs        #   HTTP SSE transport
│
├── providers/                # Multi-provider management
│   └── mod.rs                #   ProviderManager: add/edit/delete/switch API backends
│
├── conversation.rs           # Shared conversation model and API-input projection
├── runner/                   # Shared turn execution for TUI, headless, and child agents
│   ├── mod.rs                #   TurnRunner and execution events
│   ├── assembly.rs           #   AgentSpec common providers/runner; PolicySpec and memory resolution
│   ├── surface.rs            #   AgentSurface: host notifications, review, and interaction
│   ├── hooks.rs              #   TurnHook: checks and feedback around tool batches
│   ├── tools.rs              #   Ordered tool batches through ToolRegistry
│   └── stream.rs             #   API streaming and retry
│
├── response/                 # API response parsing
│   ├── mod.rs
│   ├── message_item.rs       #   MessageItem records and shared input-text extraction
│   ├── partial_response.rs   #   Streamed partial response accumulator
│   └── response_finish_reason.rs
│
├── session/                  # Multi-session persistence
│   └── mod.rs                #   SessionManager, SessionSnapshot (compatible JSON DTO), list/pick
│
├── skills/                   # Agent skills (Vercel Labs compatible)
│   ├── builtin/              #   SKILL.md files compiled into the binary
│   ├── mod.rs                #   Skill discovery (built-in + global + project), shadowing
│   └── skill.rs              #   Skill: name, description, body, source, constraints
│
├── tasks/                    # Background task system
│   └── mod.rs                #   Clone-shared TaskManager per app/server, status/io/kill
│
├── todos/                    # Per-session todo list
│   └── mod.rs                #   Todo, TodoList, sync via ~/.config/programmer/todos.json
│
├── tools/                    # Tool definitions + execution
│   ├── mod.rs                #   Tool enum, tools() list, shell(), resolve_program(), environment_info()
│   ├── provider.rs           #   ToolProvider contract and ToolRegistry routing
│   ├── command.rs            #   Shell command execution
│   ├── read_file.rs          #   Read file with offset/limit
│   ├── write_file.rs         #   Write/create file (whole-file replacement)
│   ├── edit_file.rs          #   Unique/replace-all and validated sequential batch edits
│   ├── grep.rs               #   Regex search across files
│   ├── blob.rs               #   File glob (find by name pattern)
│   ├── ask_user.rs           #   Prompt user for input (yes/no, multi-choice, text)
│   ├── configure_diagnostics.rs  # Write .programmer/diagnostics.toml
│   ├── conversation_history.rs   # Search/page exact items hidden by compaction
│   ├── diagnostics.rs        #   Run diagnostics + return current errors/warnings
│   ├── fetch.rs              #   HTTP fetch (html2text conversion)
│   ├── task.rs               #   Background task management (create/list/output/write/wait/kill)
│   ├── agent.rs              #   Sub-agent spawn/list/result/wait/cancel lifecycle
│   ├── memory.rs             #   Persistent memory remember/recall/list/update/forget tool
│   ├── todo.rs               #   Todo list management (add/list/update/delete)
│   └── mcp_bridge.rs         #   Internal: route MCP-prefixed calls to McpManager
│
└── ui/                       # Terminal UI (Ratatui)
    ├── mod.rs
    ├── ui.rs                 #   Main UI layout + render dispatch
    ├── event.rs              #   Event + coalesced redraw/status/selection scheduling
    ├── interaction.rs        #   Shared short-lived pointer-feedback animation
    ├── image_preview.rs      #   Inline image decoding, placements, and modal viewer
    ├── text.rs               #   Text styling helpers
    ├── markdown_code_block.rs    # Syntax highlighting, math, and Mermaid rendering
    ├── markdown_theme.rs         # Central midnight palette and Markdown styling
    ├── theme.rs                  # auto/light/dark config, semantic roles and final-frame conversion
    ├── tool_details.rs       #   Tool-call detail popup (arguments + output)
    └── components/
        ├── mod.rs
        ├── agent_panel.rs        # Live read-only child conversation viewer
        ├── conversation_panel/   # Scrollable chat history
        │   ├── mod.rs
        │   ├── conversation_panel.rs
        │   └── ui.rs
        ├── input_panel/          # User input textarea + pending-queue indicator
        │   ├── mod.rs
        │   ├── input_panel.rs
        │   └── ui.rs
        ├── footer/               # Status bar (mode, model, session)
        │   ├── mod.rs
        │   ├── footer.rs
        │   └── ui.rs
        ├── status_bar/           # Top bar
        │   ├── mod.rs
        │   ├── status_bar.rs
        │   └── ui.rs
        ├── completion_popup/     # Tab-completion dropdown
        │   ├── mod.rs
        │   └── ui.rs
        ├── messages/             # Per-message-type renderers; common left inset belongs to transcript_content_area()
        │   ├── mod.rs
        │   ├── assistant/        #   Assistant response (text, reasoning, tool_call, unsupported)
        │   ├── assistant_message.rs
        │   ├── error_message.rs
        │   ├── info_message.rs
        │   ├── pending_message.rs
        │   ├── tool_result.rs
        │   ├── usage_message.rs
        │   ├── user_message.rs
        │   ├── warning_message.rs
        │   └── welcome_message.rs
        ├── question_panel/       # Modal for ask_user responses
        ├── provider_panel/       # Full-screen provider manager
        ├── sidebar/              # Side panel (task list, MCP status)
        ├── skills_panel/         # Skills browser/manager
        ├── mcp_panel/            # MCP server manager
        ├── todo_panel/           # Todo list sidebar
        ├── logo/                 # Startup logo rendering
        └── panel_search.rs       # Search/filter within panels
```

## Conventions

- **Runner boundaries:** Production runner code depends on `AgentSurface`, not App or UI event types. Tool calls receive a narrow `QuestionHandler` through `ToolCtx`; `app/surface.rs` adapts questions to TUI events synchronously. Cancellation and waiting remain in the tool. Child-agent lifecycle notifications are bound in `AgentRuntime`, not passed through generic tool context. Shared input-text extraction belongs to `response/message_item.rs`.
- **Error handling:** `color_eyre::Result<T>` throughout; `.wrap_err()` for context; `?` propagation. `thiserror` for library-style error types.
- **Cancellation and queues:** Foreground events carry `cancel::OperationId`; zero is explicitly `UNTAGGED` for non-turn surfaces. `app/lifecycle.rs` centralizes begin/cancel/finish transitions: cancellation retains ownership until a terminal event, while non-terminal events require a live token. Esc cancels only the active request, not the queue. Dispatch waits for its matching terminal event; stale events cannot advance the queue. User drafts, approvals, and peer consent still block dispatch. Before any model output, restore the original draft only into an empty input with no queued user request; otherwise retain the cancelled input in conversation history. Task/agent notifications and already-authorized peer work remain eligible after cancellation, without restarting the cancelled request.
- **Async:** `#[tokio::main]` on `main()`, `tokio::spawn` for concurrent tasks. All tool execution is async.
- **Security grants:** Session filesystem grants support read or write and are operation-scoped. Existing directory grants are recursive; file grants are exact. Agent-requested sandbox-mode changes are atomically relaxation-only, including across concurrent approvals. Because the OS sandbox API exposes only subtree read/read-write rules, child policies receive only re-canonicalized recursive directory grants, and write propagation requires overlapping recursive read and write grants; redirected directories, exact-file grants, and write-only grants remain fail-closed rather than widening access. Permission and propagation checks reject pathname redirections already visible when each check runs, but pathname enforcement is not atomic against hostile concurrent replacement between checks, grant propagation, or built-in I/O.
- **Configuration:** `ProgrammerConfig` deserializes from TOML via the `config` crate. Environment variables prefixed with `Programmer` override file values. Config lives at `~/.config/programmer/config.toml`. The optional top-level `soul` value replaces only the identity/mindset section of the developer prompt.
- **Pasted image files:** `session_images.rs` saves retained clipboard bytes at send time under `session-images/<uuid>/` beside `sessions/`, using the session manager's configuration root (including the debug test override). File-list pastes and headless `--image` retain original absolute paths. `[Image #N: path]` text precedes each image in persisted API history; the user-message renderer hides standalone annotations immediately followed by an image. Temporary sessions use a process-specific directory with best-effort main-scope cleanup. Session deletion removes owned images; forks retain source paths without copying. Save failures warn and preserve the data-URL attachment.
- **Conversation media:** Data-URL images decoded by `ui/image_preview.rs` render inline and expose per-occurrence screen placements for click handling. Each conversation panel retains deduplicated compressed image bytes and header dimensions until clear, with independent LRU caches for decoded pixels (256 MiB, actual pixel bytes) and inline encodings (64 MiB). Layout does not decode pixels. Inline pixel decode/resize/encoding runs in one in-flight background job per store; render polls without waiting and paints a same-size blank until ready. Clear invalidates the job generation without starting overlapping work. Viewer requests can still rebuild pixels under the store lock. Pending visible encodings protect their sources during admission; viewer-owned pixels survive cache eviction outside its budget. Image identities and markers remain stable until the caches are invalidated together with marker-bearing paragraph caches; the modal viewer owns keyboard, mouse, and paste events until closed. The Kitty viewer streams one bounded PNG upload through a single latest-only encoder, then replaces one fixed-ID native placement with updated source crops during zoom/pan; other protocols retain their native preview path. App frame boundaries track only explicit Kitty viewer placements and delete invisible placements without releasing pixels; hidden viewers finish active uploads before cleanup is emitted. Inline Kitty Unicode virtual placements instead follow their placeholder cells and need no per-frame deletion. Remote image URLs are not synchronously fetched. Assistant inline HTTP(S) links are resolved from original cached paragraph styles by `conversation_panel/links.rs`; stationary clicks launch the browser without a shell. Drags cancel activation; ambiguous labels and unsupported link forms are inert.
- **UI themes and interaction:** `/theme [auto|light|dark]` persists the top-level `theme` setting (default `auto`). Startup OSC 11 background detection shares the ratatui-image query; missing results fall back to dark. `ui/theme.rs` resolves paired semantic UI-role tokens (decorative headings, borders, pointer press, tool summaries, and status colors are distinct) at frame presentation, leaving cached Markdown styles intact and child terminal colors untouched. `ui/interaction.rs` provides the shared 120 ms stepped hover transition; the app loop collapses TUI pointer moves to the latest position and lets the periodic frame present them without delaying keyboard or model events, then schedules coalesced redraws only while a transition is active. Embedded terminal mouse input remains unthrottled. `UiState` and each conversation panel own target state.
- **Sessions:** Stored as JSON under the platform config directory's `programmer/sessions/<uuid>.json`. Each session contains message items, history, the latest input suggestion, todos, and persisted task state. `SessionManager::load` distinguishes missing files from typed read/parse failures without renaming the original. App persistence builds an owned snapshot and acknowledges dirty state only after a successful save. `PersistenceState` allows one idle attempt per new change; a failed save is not retried by ticks or timers. New changes or explicit saves may attempt again.
- **History projections:** The Details sidebar incrementally projects appended items, including late/duplicate call-result associations; history replacement is snapshotted and projected on a worker. History-tool queries and compaction input conversion operate on owned short-lock snapshots. Archive availability uses a maintained boundary count. Edit feedback discovers its target outside the shared lock and validates version/length before applying by index. These snapshots bound lock scope to one item, not its byte size; a single huge item can still dominate a copy.
- **Task ownership:** Each application/server owns a clone-shared `TaskManager`; tool providers, child agents, task rendering, and persistence use that same instance. Independent managers isolate task IDs, lifecycle events, generation, and cleanup. Do not reintroduce a global registry.
- **Module visibility:** `pub(crate)` for internal visibility; `pub` only where needed externally. UI internals are `mod` (private). Tool modules are `pub` within `tools/`.
- **Tests:** Primarily inline `#[cfg(test)]` modules at the bottom of source files, plus CLI integration tests under `tests/`.
- **Copyright header:** GPL-3.0-or-later header block on every `.rs` file.
- **Naming:** snake_case for modules/functions, CamelCase for types.
- **No `unwrap()` in production code:** Prefer `?`, `.unwrap_or_default()`, or explicit `match`.
- **The diagnostics system** is language-agnostic: it reads `.programmer/diagnostics.toml` for checker definitions. Each checker can be a one-shot command (parsed via `rustc-json`, `tsc`, `gnu`, or regex) or an LSP server (`kind = "lsp"`). The `configure_diagnostics` tool writes this file.
- **Constants** live in `src/consts.rs` — tunable values like output length limits, concurrency caps, tick rate, and classifier budgets.
- **Prompts** are centralised in `src/prompts.rs`: system prompt, classifier instructions, plan-mode injection, and post-edit reminders. Successful `write_file`/`edit_file` calls append the reminder once per turn unless that turn successfully edits `PROGRAMMER.md`; shell commands do not trigger it. `src/app/setup.rs` owns the skippable, one-time global first-launch guide for configuring providers and assigning chat/classifier/compact/memory/title/suggestion model roles.
- **MCP integration** supports both stdio and HTTP transports. Tools are prefixed `mcp__<server>__<tool>` and merged into the advertised tool list.
- **Skills** are compiled from `src/skills/builtin/<name>/SKILL.md` or discovered from `~/.agents/skills/<name>/SKILL.md` (shared), the platform config directory's `programmer/skills/<name>/SKILL.md` (global), and `.programmer/skills/<name>/SKILL.md` (project). Precedence is project > global > shared > built-in.
