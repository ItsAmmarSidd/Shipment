# Verre architecture

## Shape

```
 desktop window (Tauri, system WebView)      browser / phone (private HTTPS)
              \                                   /
               \        HTTP + one WebSocket     /
                +----------- verre-core --------+        one Rust process
                |  server      (axum, embedded UI, auth, pairing)
                |  sessions    (live threads, event log, subscriptions, idle release)
                |  adapters    claude | codex | acp (20 built-in presets + custom ACP)
                |  history     read-only readers of each agent's own store
                |  links       parent/child sessions across agents
                |  index       ~/.verre/index.db (SQLite + FTS5)
                +-------------------------------+
                     | stdio (JSON lines), one child process tree, job object / process group
        claude -p (stream-json)   codex app-server   agy/devin/kiro-cli/dsh/codebuddy/... (acp)
```

The desktop app and `verre serve` are the same core. The Tauri shell only creates a window that loads the core's local URL, a tray icon and single-instance handling. The UI is identical in the window and in a remote browser.

## Data directory

Verre writes under `~/.verre` (`VERRE_HOME` overrides), and in the quick chat and voice folders the user may choose instead in **Settings → Storage**:

- `core.lock`: an operating system lock held for the lifetime of the core. Each data directory has one owner. To run a desktop or CLI build alongside another core, give each a different `VERRE_HOME`.
- `config.json`: `Settings` from `verre-proto`.
- `state.json`: local bootstrap token, session token hashes, paired devices and their push subscriptions, the push signing key, per-device preferences, thread and project overlays, cached agent options, official rate-limit snapshots, and the folders chosen in Settings → Storage (`locations`).
- `index.db`: thread index and full-text search. Disposable; rebuilt from the agents' stores.
- `raw/<sha256(thread-id)>.jsonl`: wire log of each session attached in Verre (4 MiB per-session ring cap preserving the launch/handshake prefix; `spawn` env values and Codex `config/read` replies redacted).
- `logs/core.log`: Verre's own diagnostic log. Lines are appended; at 256 KiB the file becomes `core.log.1`, replacing the previous one. Each voice transcription adds a line with the clip length, its peak level, the engine, the time taken and the number of characters, never the words.
- `scratch/<date>-<title>-<id>/`: the working folder of each quick chat started without a project, unless the user chose another folder for new quick chats. A quick chat keeps running in the folder it started in, because each agent resumes a session by its working folder, so earlier quick chat folders stay where they are and are still listed in `AppInfo.quickChatDirs`.
- `voice/`: offline voice runtime and models, installed only on request. A chosen voice folder replaces it; the files move with it, renamed on the same drive and copied otherwise.
- `webview/` and `webview-instances/<tag>/`: the desktop window's WebView profile on Windows and Linux.

A chosen folder must be empty or new and outside every folder Verre already uses, so Verre's files are never mixed with others.

The Windows uninstaller's **Delete the application data** option removes this folder only when every entry in it is one of the above, `rate-limits.json` or a `.tmp??????` file from an interrupted write (`apps/desktop/src-tauri/windows/hooks.nsh`; a `verre-core` test fails when the core creates an entry the list lacks). It leaves folders chosen in Settings → Storage in place. See [desktop.md](desktop.md#data-folder) for moving the folder.

Verre also reads one optional file it never writes: `rate-limits.json`, a rate-limit feed that a separate local tool may keep up to date. Verre watches it and parses at most 512 KiB of it. Missing or malformed files are ignored, and entries for unknown agents are dropped.

```json
{ "version": 1, "updatedAt": 1796246350012,
  "agents": { "codex": { "source": "Shown as the source", "override": true, "updatedAt": 1796246354535,
    "limits": [ { "label": "5h", "usedPercent": 8.5, "resetsAt": 1796255130000, "detail": "Optional second line" } ] } } }
```

The core resolves each agent's limits with one rule. An entry with `"override": true` always wins. Otherwise the newer of the agent's own reading and the feed entry wins, and either one fills in when the other is missing. Fetching quota with an agent's credentials belongs to that separate tool; Verre itself only runs an agent's own read-only quota command (for example `agy usage --json`).

See [SECURITY.md](../SECURITY.md) for the full local data boundary, redaction rules, and paired-device restrictions.

## Agent adapters

Adapters implement `verre_agent_api::Agent` and emit `SessionEvent`s. The core assigns item ordinals and produces the UI's `verre_proto::ThreadEvent`s. A multiplexed session's raw log contains the process launch, handshake, and wire traffic for that session.

Detection: a binary is looked up in `Settings.agents[id].binaryPath`, then `PATH`, then well-known install locations (npm global shims are resolved to the real executable; the Claude desktop app's bundled `claude` and Devin Desktop's bundled `devin` are fallbacks). Launchers other apps put on `PATH` to start or install an agent, such as VS Code's `bin/copilot-shim/copilot`, are skipped. Detection never installs or downloads anything.

The Linux AppImage uses bundled paths for its WebView. Agent processes and the workspace's Git, system file opener, editor, and terminal commands inherit the host environment with AppImage mount paths removed. Paths outside the bundle and configured agent environment overrides remain available.

### Codex: `codex app-server`

The native protocol of the Codex desktop app and IDE extension. One long-lived process serves every Codex thread.

- `initialize` with `clientInfo { name: "verre", title: "Verre", version }`, then `initialized`.
- New thread: `thread/start` with `cwd` only. Model, reasoning effort, approval policy and sandbox are sent only when the user changed them. Never send `baseInstructions`, `developerInstructions`, dynamic tools or config overrides.
- Turn: `turn/start`; while running, a new message uses `turn/steer`; stop is `turn/interrupt`.
- Server requests (`item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/permissions/requestApproval`, `item/tool/requestUserInput`, `mcpServer/elicitation/request`) become `InteractionRequest` items.
- History: local inventory and native `thread/turns/list` and `thread/items/list`. Continue with `thread/resume`.
- Options: `model/list` (models and their reasoning efforts), the collaboration/approval presets the server reports. Account: `account/read`, `account/login/*`, `account/rateLimits/read`.
- Mentions: `skills/list` fills the composer's `@` menu. A chosen skill is inserted as `$name` text, which Codex resolves itself; a name shared by several skills is inserted as `[$name](path)`. Mentioned files stay as paths in the text, because Codex's structured `mention` input selects skills, plugins and apps, not files.
- Everything in `~/.codex/config.toml` keeps working because Codex itself reads it: ChatGPT login, API keys, custom providers and gateways, hooks, MCP servers, skills. Verre has no provider logic.
- Generate the protocol types for the installed version with `codex app-server generate-json-schema` / `generate-ts` when in doubt; tolerate unknown fields and methods.

### Claude Code: `claude -p` with stream-json in both directions

This is the protocol the official Claude Agent SDK uses under the hood. One process per live thread.

- Start: `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages` plus `--session-id <uuid>` (new) or `--resume <id>` (existing), in the thread's cwd. Permission prompts go to the host over the stdio control channel (verify the exact flag against the installed CLI and the SDK's own spawn code).
- Never pass `--system-prompt`, `--append-system-prompt`, `--mcp-config`, `--settings`, `--setting-sources`, `--tools`, `--allowedTools`, `--bare` or `--safe-mode`. With none of them the CLI uses its own Claude Code system prompt and loads user, project and local settings, so hooks, `CLAUDE.md`, skills, plugins and MCP servers behave as in the terminal.
- Control protocol: `initialize`, `can_use_tool` (permission requests, including `AskUserQuestion`), `interrupt`, `set_permission_mode`, `set_model`, and `apply_flag_settings` for the effort level and fast mode, sent only after the user changes them. Reference: the `@anthropic-ai/claude-agent-sdk` package (types in `sdk.d.ts`) and the open-source Python SDK.
- History: `~/.claude/projects/<encoded cwd>/<session>.jsonl`, read-only. Sidechain (sub-agent) records are shown under their `Task` tool call.

### ACP agents: built-in presets & custom commands

One generic ACP v1 client (`agent-client-protocol` crate or a small hand-written JSON-RPC layer; pick whichever is lighter and more tolerant). One process per agent serves all of that agent's sessions, covering 20 built-in presets (`antigravity`, `devin`, `kiro`, `gemini`, `opencode`, `cursor`, `copilot`, `goose`, `cline`, `kimi`, `qwen-code`, `droid`, `amp`, `auggie`, `vibe`, `kilo`, `grok`, `deepseek`, `codebuddy`, `pi`) and any user-configured stdio ACP command.

- `initialize` with `clientCapabilities { fs: { readTextFile: false, writeTextFile: false }, terminal: false }` so the agent uses its own tools and Verre adds nothing.
- `session/new` with `cwd` and `mcpServers: []`. Prompts are forwarded as typed: text, images, resource links for mentioned files.
- `session/update` notifications map to items; `session/request_permission` and elicitation become `InteractionRequest`s; `session/cancel` stops a turn.
- Kiro uses `_session/steer` for plain text during an active turn, including while a permission is pending. The user message appears when Kiro reports injection. Structured inputs wait for the next turn. Kiro V3 persistent consent uses the requested resource and workspace scope. An explicitly selected permission preset is applied on session creation or live attachment. History reads and option preparation use native defaults.
- Models, modes and thinking levels come from the agent's `configOptions` / `modes` and are changed with `session/set_config_option` / `session/set_mode`.
- History: `session/list` where advertised, `session/load` to read and continue.
- Auth: when the agent answers `auth_required`, the UI offers the agent's own `authMethods`; `authenticate` runs the agent's flow. Verre never sees a credential.
- Antigravity is launched exactly as Google documents for ACP clients: the unmodified `agy` binary with the single argument `acp`, signed in with its own cached login (or any other method the agent offers, such as a Gemini API key from the environment). See `docs/agents/antigravity.md` for the policy background.
- Devin is launched as `devin acp --process-model in-process`.

## Sessions

- A thread id is `<agentId>:<nativeSessionId>`. Threads exist whether or not Verre started them; attaching a live native session to one makes it `live`.
- Each open thread keeps its items in memory and an event log with a per-thread `seq`. Clients open a thread, get the newest page of items plus the current `seq`, then receive `thread.event`s. After a reconnect the client opens the thread again and replaces its copy.
- Sending to a thread that is not live resumes the native session first (`thread/resume`, `--resume`, `session/load` or `session/resume`). If the agent cannot resume it, the thread is read-only (`resumable: false`).
- The `idleReleaseMinutes` setting controls live sessions with no running turn, open request, queued message, or post-prompt descendant still running. On multiplexed runtimes, descendant protection applies to all attached sessions. Runtime helpers that appear late can also hold the process open. Later calls restart released runtimes on demand. Background history work never keeps an agent running and launches one only under the rules in [History](#history-read-only).
- Windows uses a Job Object with `KILL_ON_JOB_CLOSE` for each owned process tree. On Unix a watchdog in the original process group detects stop, drop, and loss of the core, including a hard kill. It kills the original group. On Linux (`/proc`) and macOS (`libproc`) it also checks the descendant tree every 50 ms and at shutdown, and kills recorded descendants that moved to other groups or sessions after checking PID and start time. This covers up to 8,192 tracked processes per tree. A process that leaves the group and is reparented between snapshots can escape Unix tracking. Browsers launched through the system sign-in flow outside the owned process tree remain under system control.

## History (read-only)

The history readers produce `ThreadSummary` rows for the index and items on demand:

| Agent | Listing | Items | Continue |
|---|---|---|---|
| Codex | Native state DB, archived and active rollouts, stored history projections, and cached Desktop catalogs. `thread/list` on installations without a readable state DB. | Paged native turns and items, with a read-only projection or rollout fallback, including split and compressed segments. Catalog-only sessions have titles and no local body. | `thread/resume` for local sessions |
| Claude Code | scan `~/.claude/projects/**/*.jsonl` | parse the JSONL | `--resume <id>` |
| Antigravity (CLI store) | `~/.gemini/antigravity-cli` read like the desktop store, merged with ACP `session/list` when Verre asks the agent. The CLI's own logs tell print, ACP and interactive runs apart; each log is read again only after it changes. | `conversations/<id>.db`, then ACP `session/load` | same session |
| Antigravity (desktop app store) | `~/.gemini/antigravity/conversation_summaries.db` | `conversations/<id>.db` (`steps` protobuf, decoded best-effort; text from the FTS tables) | read-only unless ACP can load it |
| DeepSeek Harness | ACP inventory plus read-only V4 logs from the DSH session store. Archive state comes from the local DSH workspace registry and is overridden by explicit Verre choices. | V4 JSONL or Zstandard session logs, with ACP replay where supported. | ACP session/resume |
| Devin | Read-only local SQLite inventory on Windows where available, otherwise ACP `session/list` | Read the saved main chain from SQLite when available, otherwise ACP `session/load`. | same session via ACP |
| Kiro and custom ACP | ACP `session/list` | ACP `session/load`. Kiro's native JSONL can supply verified turn boundaries and elapsed time for matching replayed prompts. | native ACP capabilities |

Foreign SQLite readers take no write or exclusive locks and create no files. A WAL database is read with `mode=ro`, using a shared read mark for the duration of one short batch in the Antigravity store. An unavailable WAL is retried on a subsequent scan. A database without a WAL can be opened with `immutable=1`. The index stores summaries and searchable text only and can be deleted at any time. A file watcher keeps threads that are being written by other apps fresh. Watching must not keep files locked on Windows.

The core opens `index.db` before serving requests. One worker per agent lists metadata and reads changed transcripts one at a time. The native mark and successfully indexed mark are separate, so interrupted work resumes without listing again. The indexed mark records the transcript's own file when there is one, so a rewritten summary or title updates the sidebar row without re-reading the transcript. A transcript that fails to index is retried when its file changes or the user refreshes. Devin's local snapshot supports browsing and indexing while another process holds the native session or before ACP sign-in. It dates each session by its last message, because Devin also moves the session's activity time when an idle session is released. Resuming still requires ACP sign-in and the native session lock.

Asking an agent for its sessions can launch it, and agents write their own logs and caches when they start, so the workers keep protocol calls rare:

- File notifications on an agent's own store trigger debounced scans of that store while a client is on screen; otherwise the changes wait for the slow fallback scan, which also covers missed events (every minute, or every 5 seconds while a watch could not be set up). The fallback scan reuses what it read from Codex's and Antigravity's databases while their files and WAL files are unchanged. A watch is set up only while the agent is enabled, and again after its folder was deleted and created anew. Notifications on SQLite `-shm` files are ignored, and an empty Antigravity WAL file does not count as a change to its conversation.
- Nothing is asked while no client is on screen, except when the user refreshes or signs in. Agents whose sessions are readable on disk (Claude, Codex, Antigravity, DeepSeek) are read from disk and asked only while their process is already running for something else, at most once a minute. A store whose files turn out not to list its sessions is asked once, and again whenever those files change while a client is on screen.
- Protocol-only agents (Kiro, Devin, other ACP agents) are asked only while a client reports that it is on screen (`app.presence`): the first time one is, when someone comes back after more than two minutes, when the folder where the agent records sessions changes (Kiro's `~/.kiro/sessions`, Devin's store), while one of its threads is open on a client that is on screen, and otherwise every ten minutes. A client that never reported counts as on screen; one silent for 75 seconds does not. Each of these waits at least a minute after the previous call.
- An ACP agent that lists a session without a title gets the first line of its preview, else the title Verre already knows (from the first message of a session started in Verre), else "Untitled conversation". Opening a session the agent cannot replay shows a notice in place of the history; the search index keeps what it already holds for it. A session the agent cannot find when asked to continue it becomes read-only until Verre restarts.
- An agent whose binary is missing is never asked; sessions it left on disk are still read, and a refresh looks for the binary again. A failing agent is retried with a delay that doubles from one minute to thirty, and the same error is logged once.

`ThreadSource` comes from the agent's own records, with one exception: a session Verre created or forked is remembered in `~/.verre/state.json` and keeps `ThreadSource::Verre` after the agent's store reports how it was launched (for example Claude's `sdk-cli` entrypoint). A Verre session is never internal. Internal means the native record says the session was non-interactive or a sub-agent, or that it never had a single step; Verre does not infer it from prompt text, because wrapper conventions belong to the user, not to the product.

`updatedAt` is the newest event timestamp recorded in the native session, not the file's modification time. Agents append untimestamped metadata (titles, tool lists, lineage) long after the conversation, so mtime is only a fallback when a record carries no timestamps.

Historical `TurnEnd` items carry completion metadata supported by the source. A generic ACP replay can infer a boundary when a settled answer is followed by the next user input. Native completion events can also close the final turn. Timestamps, elapsed time and token usage are optional.

### Native response references

The web client recognizes standalone `visualize` references and inline citations in agent messages. When a completed response approaches the viewport, the client can request an HTML file under the conversation's working directory with `workspaceOnly: true`. The same relative-path and link checks apply locally and remotely. Only declarative `data-viz-chart` JSON from an inert template is rendered. Verre draws supported line and bar charts itself, without executing file scripts or loading external resources. Other formats retain a source-file action. Citation numbers identify the original source IDs within a message when no URL is available. Copies and Markdown exports preserve paths and source IDs. Native history and raw events stay unchanged.

## Background work

An agent's tools can leave processes running after its turn ends (background shells, delegated agents). Each runtime records its existing child processes before the first user prompt. Live descendants that appear after that snapshot count as possible background work across turns and sessions on that runtime. Idle release waits for them because releasing the agent process ends its tree. `threads.detach` refuses with `background_work` until the client confirms with `force`. Conversation rollback has its own `allowBackgroundRelease` confirmation and rechecks the conversation before releasing the session. Every release is logged with its reason. Verre never prompts the agent when background work finishes; whether the agent resumes on its own is native behaviour.

## Links between agents

When an agent starts a delegated session, the child runtime stores it separately. The linker looks for the parent tool call using the following evidence.

1. **Exact**. The agent's store names the parent, or the launch returned the child's session ID. A later read of the same background shell handle can supply this output for the launch.
2. **Prompt**: the child's first user message is contained in the parent's command line or in a file that command read from stdin.
3. **Heuristic**. A CLI invocation in the same working directory whose time window contains the child's start. A command Verre cannot interpret (a script, a wrapper) qualifies as a launch when it ran in the background or for at least 10 seconds; a non-interactive child in the same directory that started within 60 seconds of it, and while it was running, links when exactly one launch matches. No wrapper syntax is parsed.

A link sets `ThreadSummary.parent` on the child and adds the child to `ToolCall.childThreadIds` on the parent's tool call. Links are recomputed incrementally as either side changes, so a running child shows up under the running tool call and streams as its file grows.

Matching prefers exact evidence, then prompts, then matching directories and execution windows. Known timestamps rule out a child that started before the parent call. Ambiguous matches at the strongest tier stay unlinked unless the native store identifies a parent. Native sub-agent sessions appear under their parents when that relationship is available. Inline sidechains remain timeline items.

`verre threads` lists indexed roots, including archived roots. `verre threads --children-of <id>` lists children. `verre threads --search <phrase>` searches titles and messages. Both leave out automated and internal sessions unless `--include-internal` is given. `verre links` lists the tier and both thread IDs and titles.

## Server and remote access

- The server binds `127.0.0.1`. The desktop client can explicitly enable remote access and start Tailscale Serve on HTTPS port `8443` for the machine's Tailscale DNS name. Verre runs a process-scoped Serve entry in the background. Disabling remote access or exiting removes that entry. If the Serve process exits, Core clears its address and pending pairing code, disconnects its clients, and publishes the new status. Verre refuses to take an occupied port `8443`.
- The host can instead explicitly allow one HTTPS origin served by an independently managed reverse proxy. The proxy forwards HTTP and WebSocket to the same loopback Core instance. A headless host can declare the origin with `verre serve --port … --remote-url …`. See [remote access](remote.md).
- LAN access binds a second listener on the private IPv4 address of the interface that carries the default route (same port when free), serving the same app over plain HTTP. Requests on it are classified by the listener, never by `Host`: they must name that exact address, accept only an `http` origin, never reach local token exchange, and use the TCP peer for pairing limits (`X-Forwarded-For` is ignored). Stopping LAN access closes the listener and its sockets.
- With `remoteResume` on, the server restarts the method kept in `state.json` (`remote`, cleared when the user stops remote access) at launch, retrying for about a minute while Tailscale or the network comes up; the last failure is reported as `resumeError`.
- All HTTP routes and WebSocket upgrades check `Host` and any supplied `Origin`. The active remote authority must match the configured proxy or Verre's active Serve entry. Only the loopback origin supports local token exchange. Stopping remote access or switching its origin clears the pairing code and disconnects sockets on the old origin.
- The desktop exchanges its bootstrap token for a local session token. Remote devices exchange a single-use, 10-minute code for a paired session token. Global and per-peer budgets apply to each pairing code. The core stores session hashes and validates the supplied token in `app.hello` or the HTTP bearer header. WebSockets must authenticate within four seconds. Disabling remote access or revoking a device closes its remote sockets. The local client can revoke its issued session tokens through `remote.revokeDevice` with device ID `local`.
- HTTP endpoints: `GET /api/health`, `POST /api/auth/local`, `POST /api/auth/pair`, `GET /api/ws`, and the static UI with SPA fallback. Everything else goes over the WebSocket (see `docs/API.md`).
- The UI is embedded in the binary from `apps/web/dist`. In development `VERRE_WEB_DIR` serves it from disk, and the Vite dev server proxies `/api` to the core.

## Feature flags

- Unfinished user-visible work sits behind a development-only flag. The Rust list is `crates/verre-core/src/flags.rs` and its web mirror is `apps/web/src/lib/flags.ts`; flags are declared nowhere else and are never a setting.
- A development build turns one on with `--features dev-flags` (on `verre-cli` or `verre-desktop`, for example `cargo build -p verre-desktop --features dev-flags`) plus `VERRE_DEV_FLAGS=<id>[,<id>]` at run time. The core reports the flags that are on in the `app.hello` reply (`devFlags`).
- Release builds never enable the `dev-flags` feature, so the variable is ignored and `devFlags` is always empty. Each flag is deleted when its milestone ships.

## Verifiable cleanliness

1. **Raw view.** `threads.raw` returns the wire log, including the command line and the names of environment overrides used to start the agent. Environment override values are masked.
2. **Footprint test.** An integration test runs full sessions against fake agents with `HOME`/`USERPROFILE` pointed at a temp directory, snapshots the tree before and after, and fails on any change outside `.verre` that the fake agent did not make itself.
3. **No-injection test.** For every adapter, a test sends a prompt through a fake agent and asserts that the user text arrives byte-for-byte and that no system prompt, instruction, tool or MCP field is present in any outgoing message.
4. **Orphan test.** Start agents, kill the core hard, assert no child survives.

## Milestones

- **M0** core skeleton, three adapters, `verre probe <agent>` (new session, one prompt, streaming, one permission round-trip, resume by id) with wire logs.
- **M1** server + UI + desktop shell on Windows: new and continued threads for all four agents.
- **M2** history for all four agents, filters, full-text search.
- **M3** links between agents, live child sessions.
- **M4** remote access: pairing, `tailscale serve`, phone layout, reconnect.
- **M5** macOS and Linux builds, installers, `verre serve`, docs.
