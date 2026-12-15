//! Envelopes, methods and events of the UI protocol.
//!
//! Transport: one WebSocket at `/api/ws`, JSON text frames.
//! - client -> server: [`RpcRequest`]
//! - server -> client: [`RpcResponse`] (has `id`) or [`ServerEvent`] (has `event`)
//!
//! The method catalogue lives in `docs/API.md`; parameter and result types are below.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::*;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RpcRequest {
    #[ts(type = "number")]
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    NotFound,
    /// The agent binary is missing or failed to start.
    AgentUnavailable,
    /// The agent needs the user to sign in first.
    AuthRequired,
    /// The thread is read-only history that the agent cannot continue.
    NotResumable,
    Busy,
    /// Processes started by the thread are still running; retry with `force` to end them.
    BackgroundWork,
    DeliveryUnknown,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

/// Exactly one of `result` and `error` is present.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct RpcResponse {
    #[ts(type = "number")]
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "event", content = "data", rename_all_fields = "camelCase")]
#[ts(export)]
#[allow(clippy::large_enum_variant)]
pub enum ServerEvent {
    #[serde(rename = "app.resync")]
    AppResync {},
    /// Sent only for threads this connection opened. `seq` increases by one per thread.
    #[serde(rename = "thread.event")]
    Thread {
        thread_id: String,
        #[ts(type = "number")]
        seq: u64,
        event: ThreadEvent,
    },
    #[serde(rename = "thread.completed")]
    ThreadCompleted { thread: ThreadSummary },
    #[serde(rename = "threads.upserted")]
    ThreadsUpserted { threads: Vec<ThreadSummary> },
    #[serde(rename = "threads.removed")]
    ThreadsRemoved { thread_ids: Vec<String> },
    #[serde(rename = "agents.updated")]
    AgentsUpdated { agents: Vec<AgentInfo> },
    #[serde(rename = "agents.changed")]
    AgentChanged { agent: AgentInfo },
    #[serde(rename = "projects.updated")]
    ProjectsUpdated { projects: Vec<Project> },
    /// Background history indexing progress for one agent.
    #[serde(rename = "index.progress")]
    IndexProgress {
        agent_id: String,
        scanned: u32,
        total: u32,
        done: bool,
    },
    #[serde(rename = "remote.updated")]
    RemoteUpdated { status: RemoteStatus },
    /// Settings → Storage changed where quick chats or voice models are kept.
    #[serde(rename = "storage.updated")]
    StorageUpdated { status: StorageStatus },
    /// Local desktop shell request to focus a specific thread (e.g. notification click). Only
    /// local clients receive it; paired devices stay where they are.
    #[serde(rename = "app.navigate")]
    AppNavigate { thread_id: String },
    /// Download and install progress for the on-demand local voice engine.
    #[serde(rename = "voice.progress")]
    VoiceProgress {
        stage: String,
        #[ts(type = "number")]
        downloaded_bytes: u64,
        #[ts(type = "number")]
        total_bytes: u64,
        done: bool,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Empty {}

// --- app ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct HelloParams {
    pub client_name: String,
    pub protocol_version: u32,
    /// The session string from `POST /api/auth/local` or `/api/auth/pair`. A connection can call nothing
    /// else until a hello with a valid session succeeded.
    pub session: Option<String>,
}

/// Body of a successful `POST /api/auth/local` or `POST /api/auth/pair`. The client keeps `session` in
/// origin-scoped storage and presents it in `app.hello` and as `Authorization: Bearer` on HTTP calls.
/// Verre sets no cookies.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthSession {
    pub session: String,
    pub remote_client: bool,
}

/// UI preferences of the calling device (theme, language, layout). Opaque to the core.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Prefs {
    pub prefs: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AppInfo {
    pub version: String,
    pub protocol_version: u32,
    /// `windows`, `macos` or `linux`: the machine the core runs on.
    pub platform: String,
    pub hostname: String,
    pub home_dir: String,
    /// Verre's data folder. Quick chats and voice models may be kept elsewhere (`storage.status`).
    pub data_dir: String,
    /// Every folder whose subfolders are Verre quick chats: the one new chats go to first, then
    /// the folders earlier ones still run in.
    pub quick_chat_dirs: Vec<String>,
    /// This connection comes from another device.
    pub remote_client: bool,
    /// Development-only feature flags that are on. Always empty in release builds; never a
    /// user setting.
    pub dev_flags: Vec<String>,
}

// --- agents ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentsResult {
    pub agents: Vec<AgentInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthenticateParams {
    pub agent_id: String,
    pub method_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct AgentOptionsParams {
    pub agent_id: String,
    pub cwd: Option<String>,
    /// Choices already made in the new-thread form (option id to value). Dependent options, such as the
    /// thinking levels of the chosen model, are returned for these choices.
    pub selected: Option<BTreeMap<String, String>>,
    /// The user explicitly asked to load options from the agent. Only then may an agent that reports its
    /// options per session create one; that session is used for the thread the user starts next.
    pub prepare: Option<bool>,
}

/// What the user needs to finish a sign-in that continues outside Verre (device-code flows).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AuthenticateResult {
    pub message: Option<String>,
    pub url: Option<String>,
    pub code: Option<String>,
}

/// What a new thread of this agent would start with. Comes from the agent, possibly cached.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentOptionsResult {
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    /// Nothing is cached yet and this agent only reports options from a session. The UI offers an explicit
    /// "load options" action (`prepare`) and otherwise starts the thread with the agent's defaults.
    #[serde(default)]
    pub needs_session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentMentionsParams {
    pub agent_id: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentMentionsResult {
    pub targets: Vec<MentionTarget>,
}

// --- projects ----------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectsResult {
    pub projects: Vec<Project>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectArchiveResult {
    pub archived_count: u32,
    #[serde(default)]
    pub archived_thread_ids: Vec<String>,
}

/// Parameters for `projects.add`, `projects.remove`, and `projects.archiveThreads`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProjectAddParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ProjectUpdateParams {
    pub path: String,
    pub name: Option<String>,
    pub pinned: Option<bool>,
    pub hidden: Option<bool>,
}

// --- threads -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadsListParams {
    pub project_path: Option<String>,
    pub agent_ids: Option<Vec<String>>,
    pub sources: Option<Vec<ThreadSource>>,
    /// Only the sessions started by this thread.
    pub parent_id: Option<String>,
    /// Include sessions that have a parent in a flat listing. Default false: they are reached through the parent.
    pub include_children: Option<bool>,
    /// Include automated or internal background sessions (`ThreadSummary.internal`). Default false.
    pub include_internal: Option<bool>,
    pub include_archived: Option<bool>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadsListResult {
    /// Newest first.
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadOpenParams {
    pub thread_id: String,
    /// How many of the newest items to return. Default 200.
    pub limit: Option<u32>,
}

/// Opening a thread also subscribes the connection to its `thread.event`s after `seq`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadOpenResult {
    pub thread: ThreadSummary,
    /// Oldest first.
    pub items: Vec<Item>,
    pub has_more: bool,
    #[ts(type = "number")]
    pub seq: u64,
    pub options: Vec<ConfigOption>,
    pub commands: Vec<SlashCommand>,
    pub usage: ThreadUsage,
    #[serde(default)]
    pub queue: Vec<QueuedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadIdParams {
    pub thread_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadDetachParams {
    pub thread_id: String,
    /// Detach even when processes started during the latest turn are still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadItemsParams {
    pub thread_id: String,
    /// Return items with an ordinal below this one.
    #[ts(type = "number")]
    pub before: u64,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadItemsResult {
    pub items: Vec<Item>,
    pub has_more: bool,
}

/// Find within one thread, including history the client has not loaded.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindParams {
    pub thread_id: String,
    /// Literal, case-insensitive text. Only user and agent messages are searched.
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindMatch {
    pub item_id: String,
    #[ts(type = "number")]
    pub ordinal: u64,
    /// Non-overlapping occurrences in the message text.
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadFindResult {
    /// Oldest first.
    pub matches: Vec<ThreadFindMatch>,
}

/// One user turn of a thread, for navigating long conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadTurn {
    /// The user message that starts the turn.
    pub item_id: String,
    #[ts(type = "number")]
    pub ordinal: u64,
    /// The start of the user's text.
    pub prompt: String,
    /// The start of the turn's last agent message.
    pub reply: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadTurnsResult {
    /// Oldest first, including history the client has not loaded yet.
    pub turns: Vec<ThreadTurn>,
}

/// Create a native session and send the first message. `content` goes to the agent unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadStartParams {
    pub agent_id: String,
    pub cwd: String,
    pub content: Vec<ContentBlock>,
    /// Option id to value, for options the user changed from the agent's defaults.
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recover_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadResult {
    pub thread: ThreadSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSendParams {
    pub thread_id: String,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub recover_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadQueueCancelParams {
    pub thread_id: String,
    pub queue_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadQueueCancelResult {
    pub cancelled: Option<QueuedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadForkParams {
    pub thread_id: String,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRollbackParams {
    pub thread_id: String,
    pub before_turn_id: String,
    pub last_seen_user_message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub allow_background_release: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSideQuestionParams {
    pub thread_id: String,
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSideQuestionResult {
    pub answer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRewindFilesParams {
    pub thread_id: String,
    pub user_message_id: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RewindFilesResult {
    pub can_rewind: bool,
    pub dry_run: bool,
    pub error: Option<String>,
    pub files_changed: Vec<String>,
    #[ts(type = "number | null")]
    pub insertions: Option<u64>,
    #[ts(type = "number | null")]
    pub deletions: Option<u64>,
    /// How many files the agent left alone because a link made restoring them unsafe.
    /// Only a real rewind reports it; a preview always says 0.
    #[ts(type = "number")]
    pub skipped_links: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadSetOptionParams {
    pub thread_id: String,
    pub option_id: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OptionsResult {
    pub options: Vec<ConfigOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRespondParams {
    pub thread_id: String,
    pub request_id: String,
    pub resolution: RequestResolution,
}

/// Verre-local metadata only; never written into the agent's own store.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadUpdateParams {
    pub thread_id: String,
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadAcknowledgeFailureParams {
    pub thread_id: String,
    pub failure_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct ThreadRawParams {
    pub thread_id: String,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ThreadRawResult {
    /// Oldest first. Empty for history that was never attached in Verre.
    pub entries: Vec<RawEntry>,
}

// --- search ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct SearchParams {
    pub query: String,
    pub limit: Option<u32>,
    /// Also return threads of hidden projects. Default false.
    pub include_hidden: Option<bool>,
    /// Include automated or internal background sessions (`ThreadSummary.internal`). Default false.
    pub include_internal: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchHit {
    pub thread: ThreadSummary,
    /// The best-matching message, when the hit is not only the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub item_id: Option<String>,
    /// Matching text with the match wrapped in `<mark>`...`</mark>`; everything else is plain text.
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchResult {
    /// Best first. Archived threads are included but rank lower; `thread.archived` marks them.
    pub hits: Vec<SearchHit>,
}

// --- fs (for the folder picker and @-mentions; read-only) --------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct FsListParams {
    /// Absolute directory. Omitted: the home directory.
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsListResult {
    pub path: String,
    pub parent: Option<String>,
    /// Directories first, then files, each sorted by name. Drive roots on Windows when `path` is empty.
    pub entries: Vec<FsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct FsFindParams {
    pub cwd: String,
    /// Fuzzy file-name query. Honors `.gitignore`.
    pub query: String,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FsFindResult {
    /// Paths relative to `cwd`, with forward slashes.
    pub paths: Vec<String>,
}

// --- workspace (read-only Git inspection & desktop external open) ------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspacePathParams {
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspaceFileParams {
    pub cwd: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[ts(export)]
pub enum FilePreviewContent {
    Text {
        text: String,
        language: Option<String>,
        truncated: bool,
    },
    Image {
        mime_type: String,
        base64: String,
    },
    /// A valid PDF within the preview size cap; clients fetch the bytes over `/api/workspace/file`.
    Pdf {},
    Unsupported {
        reason: String,
    },
    /// The path names a folder; clients open it in the file manager instead.
    Directory {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorkspaceFileResult {
    pub path: String,
    pub resolved_path: String,
    #[ts(type = "number")]
    pub size_bytes: u64,
    pub content: FilePreviewContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
    pub is_current: bool,
    pub detached: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreesResult {
    pub is_repo: bool,
    pub main_root: Option<String>,
    pub worktrees: Vec<WorktreeInfo>,
}

/// Start a task in a new Git worktree beside the project. Desktop only.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeCreateParams {
    /// Any folder inside the project.
    pub cwd: String,
    /// The task title; the branch name is made from it without asking a model.
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeCreateResult {
    pub path: String,
    pub branch: String,
    /// A sentence to show as it is: the project's own `post-checkout` hook failed or was
    /// stopped, or an earlier try of this request left something behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreePathParams {
    pub path: String,
}

/// What deleting a worktree would do. Read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeRemovalCheck {
    /// Why this folder can never be deleted from here, or why not now (an agent is running in it).
    pub blocked_reason: Option<String>,
    pub changed_files: u32,
    pub branch: Option<String>,
    pub branch_merged: bool,
}

/// Delete a worktree. Desktop only.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeRemoveParams {
    pub path: String,
    /// The changed-file count the user saw and confirmed; the core refuses if it differs.
    pub confirmed_changed_files: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WorktreeRemoveResult {
    pub branch: Option<String>,
    pub branch_deleted: bool,
    pub branch_kept_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitFileChange {
    /// Path relative to the repository root, using forward slashes.
    pub path: String,
    /// `modified`, `added`, `deleted`, `renamed`, `untracked`, or `other`.
    pub status: String,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitStatusResult {
    pub is_repo: bool,
    pub root: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
    pub files: Vec<GitFileChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitDiffParams {
    pub cwd: String,
    /// File path relative to the repository root (or `cwd`).
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GitDiffResult {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    /// Unified diff text when available (capped for large files).
    pub diff: Option<String>,
    pub binary: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum OpenTarget {
    Folder,
    Terminal,
    Editor,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct OpenExternalParams {
    pub cwd: String,
    pub target: OpenTarget,
    /// Optional file path (relative to `cwd` or inside `cwd`) when `target` is `editor`.
    pub path: Option<String>,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct NotifyParams {
    pub title: String,
    pub body: String,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct BadgeParams {
    pub count: u32,
}

/// Whether this connection's page is on screen.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PresenceParams {
    pub visible: bool,
}

/// Web Push for the calling device. Available to paired devices on an HTTPS connection; the desktop
/// window uses native notifications instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PushStatus {
    pub available: bool,
    /// The host's application server key (uncompressed P-256 point, base64url) for
    /// `PushManager.subscribe`.
    pub public_key: Option<String>,
    pub subscribed: bool,
}

/// A browser push subscription. Only the push services of major browsers are accepted.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PushSubscribeParams {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub labels: PushLabels,
}

/// Notification text in the device's language; the host has no translations of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct PushLabels {
    pub finished: String,
    pub needs_input: String,
    pub failed: String,
    /// Sent once after subscribing, to confirm delivery.
    pub enabled: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NotificationMode {
    Off,
    #[default]
    Notifications,
    Sound,
    NotificationsAndSound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BadgeScope {
    #[default]
    Attention,
    NeedsInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BadgeClearMode {
    #[default]
    OnThreadOpen,
    OnWindowFocus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct NotificationSettings {
    pub mode: NotificationMode,
    pub on_complete: bool,
    pub on_input: bool,
    pub on_error: bool,
    pub background_only: bool,
    pub badge_enabled: bool,
    pub badge_scope: BadgeScope,
    pub badge_clear: BadgeClearMode,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            mode: NotificationMode::Notifications,
            on_complete: true,
            on_input: true,
            on_error: true,
            background_only: true,
            badge_enabled: true,
            badge_scope: BadgeScope::Attention,
            badge_clear: BadgeClearMode::OnThreadOpen,
        }
    }
}

// --- settings ----------------------------------------------------------------------------------

/// Per-agent launch settings. Verre passes nothing to an agent beyond what is listed here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct AgentSettings {
    pub enabled: bool,
    /// Use this binary instead of the one found on the machine.
    pub binary_path: Option<String>,
    /// Extra command-line arguments appended as given.
    pub extra_args: Vec<String>,
    /// Extra environment variables for the agent process.
    pub env: BTreeMap<String, String>,
}

/// A user-defined ACP agent: any command that speaks ACP on stdio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CustomAcpAgent {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Voice dictation configuration. No API keys or credentials are ever stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct VoiceSettings {
    pub model_id: Option<String>,
    /// Recognition language (`zh`, `en`, `ja`, `ko`, `yue`). None detects it.
    pub language: Option<String>,
    /// One entry per line: a word the model should favour, or `spoken = written` to replace
    /// `spoken` after recognition.
    pub terms: Vec<String>,
    /// Favour common developer terms when the model supports hotwords.
    pub developer_terms: bool,
    /// Drop standalone hesitation sounds such as "um" and "uh".
    pub remove_fillers: bool,
    /// Optional local OpenAI-compatible `/v1/audio/transcriptions` URL.
    pub endpoint_url: Option<String>,
    /// Optional model name sent to `endpoint_url`.
    pub endpoint_model: Option<String>,
    /// Optional local OpenAI-compatible `/v1/chat/completions` URL that tidies transcripts.
    pub cleanup_url: Option<String>,
    /// Model name sent to `cleanup_url`.
    pub cleanup_model: Option<String>,
    /// Extra instructions appended to the built-in cleanup instructions.
    pub cleanup_instructions: Option<String>,
    /// Spoken -> written map from older versions, folded into `terms` when loaded.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub replacements: BTreeMap<String, String>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            model_id: None,
            language: None,
            terms: Vec::new(),
            developer_terms: true,
            remove_fillers: false,
            endpoint_url: None,
            endpoint_model: None,
            cleanup_url: None,
            cleanup_model: None,
            cleanup_instructions: None,
            replacements: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    #[ts(type = "number")]
    pub download_bytes: u64,
    pub installed: bool,
    #[ts(type = "number")]
    pub installed_bytes: u64,
    pub active: bool,
    pub native_punctuation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceStatus {
    pub supported: bool,
    pub installed: bool,
    pub installing: bool,
    pub ready: bool,
    /// `local`, `endpoint`, or `uninstalled`.
    pub mode: String,
    pub model_name: String,
    #[ts(type = "number")]
    pub download_bytes: u64,
    #[ts(type = "number")]
    pub installed_bytes: u64,
    pub error: Option<String>,
    pub active_model_id: String,
    pub models: Vec<VoiceModelInfo>,
    /// The active engine accepts `VoiceSettings.language`; otherwise it always detects the language.
    pub language_hint: bool,
    /// Transcripts go through `voice.cleanup` before they are inserted.
    pub cleanup: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct VoiceModelParams {
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct VoiceTranscribeParams {
    /// Base64-encoded 16 kHz mono 16-bit PCM WAV audio.
    pub audio_base64: String,
    /// Optional language hint (`auto`, `zh`, `en`, `ja`, `ko`, `yue`).
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceTranscribeResult {
    pub text: String,
    #[ts(type = "number")]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceCleanupParams {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct VoiceCleanupResult {
    pub text: String,
}

// --- storage -----------------------------------------------------------------------------------

/// A folder Verre writes to on the machine running the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageFolder {
    pub path: String,
    /// Size of the files in it. Links are not followed.
    #[ts(type = "number")]
    pub bytes: u64,
    /// Chosen by the user instead of the default.
    pub custom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageStatus {
    /// The data folder, without the quick chat and voice folders listed below.
    pub data: StorageFolder,
    /// Where new quick chats get their folders.
    pub quick_chats: StorageFolder,
    /// Every other folder in `AppInfo.quick_chat_dirs`, newest first: quick chats from before
    /// the location changed keep running there. A folder may since be empty or gone.
    pub earlier_quick_chats: Vec<StorageFolder>,
    pub voice: StorageFolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StorageKind {
    QuickChats,
    Voice,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields)]
pub struct StorageSetParams {
    pub kind: StorageKind,
    /// An absolute path to an empty or missing folder. Omitted returns to the default.
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct Settings {
    /// Keyed by agent id. Missing entries mean defaults (enabled, auto-detected binary).
    pub agents: BTreeMap<String, AgentSettings>,
    pub custom_acp_agents: Vec<CustomAcpAgent>,
    /// Stop an idle agent process after this many minutes; the session is resumed on demand. 0 disables.
    pub idle_release_minutes: u32,
    /// Keep running in the tray when the window is closed.
    pub close_to_tray: bool,
    /// Fixed port for the local server. 0 picks a free port.
    pub port: u16,
    /// Turn remote access back on at launch when it was on as Verre last quit.
    pub remote_resume: bool,
    /// Preferred external editor (`auto` / None, `cursor`, `code`, `zed`, `system`, or a command).
    pub external_editor: Option<String>,
    /// Show native desktop notifications when background threads need input or finish.
    pub notifications_enabled: bool,
    pub notifications: NotificationSettings,
    pub voice: VoiceSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            agents: BTreeMap::new(),
            custom_acp_agents: Vec::new(),
            idle_release_minutes: 30,
            close_to_tray: false,
            port: 0,
            remote_resume: false,
            external_editor: None,
            notifications_enabled: true,
            notifications: NotificationSettings::default(),
            voice: VoiceSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SettingsUpdateParams {
    /// JSON merge patch (RFC 7386) applied to [`Settings`].
    pub patch: Value,
}

// --- remote access -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TailscaleStatus {
    pub installed: bool,
    pub running: bool,
    /// This machine's MagicDNS name, e.g. `host.tailnet.ts.net`.
    pub dns_name: Option<String>,
    /// The tailnet has MagicDNS and HTTPS certificates turned on, which Serve needs.
    pub https_ready: bool,
    /// The `https://` address when `tailscale serve` is forwarding to Verre.
    pub serve_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteDevice {
    pub id: String,
    pub name: String,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number | null")]
    pub last_seen_at: Option<i64>,
    /// The device making this request.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteStatus {
    /// Paired devices may connect. The server listens on loopback, plus this computer's
    /// local network address while LAN access is on.
    pub enabled: bool,
    pub port: u16,
    pub tailscale: TailscaleStatus,
    #[serde(default)]
    pub external_url: Option<String>,
    /// Plain-HTTP address on the local network while LAN access is on.
    #[serde(default)]
    pub lan_url: Option<String>,
    /// Why turning remote access back on at launch failed.
    #[serde(default)]
    pub resume_error: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub pairing_expires_at: Option<i64>,
    pub devices: Vec<RemoteDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteSetParams {
    pub enabled: bool,
    /// Also start or stop `tailscale serve` for Verre's port.
    #[serde(default)]
    pub tailscale_serve: bool,
    #[serde(default)]
    #[ts(optional)]
    pub external_url: Option<String>,
    /// Listen on this computer's local network address over plain HTTP.
    #[serde(default)]
    pub lan: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Pairing {
    /// Short one-time code the user types on the new device.
    pub code: String,
    /// Link that opens Verre on the new device with the code filled in, when a remote URL is known.
    pub url: Option<String>,
    #[ts(type = "number")]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct RemoteRevokeParams {
    pub device_id: String,
}
