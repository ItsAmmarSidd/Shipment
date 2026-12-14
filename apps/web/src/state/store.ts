import { create } from "zustand";
import { authApi, client } from "~/api/client";
import { type ConnectionStatus, RpcFailure } from "~/api/protocol";
import { getSession, pairedDraftStorageKey } from "~/api/session";
import type {
  AgentInfo,
  AppInfo,
  ConfigOption,
  ContentBlock,
  GitStatusResult,
  Item,
  OpenTarget,
  Project,
  QueuedMessage,
  RemoteStatus,
  StorageStatus,
  RequestResolution,
  RewindFilesResult,
  ServerEvent,
  Settings,
  SlashCommand,
  ThreadEvent,
  ThreadOpenResult,
  ThreadStatus,
  ThreadSummary,
  ThreadUsage,
  VoiceStatus,
  WorktreesResult,
} from "~/api/types";
import { translate } from "~/i18n";
import { getDesktopChrome, subscribeDesktopChrome } from "~/lib/desktopChrome";
import { normalizePathKey } from "~/lib/format";
import { syncPush } from "~/lib/push";
import { insertBlock } from "~/lib/quote";
import { randomId } from "~/lib/utils";
import {
  type NotificationKind,
  computeBadgeCount,
  hasPopup,
  hasSound,
  playNotificationChime,
  resolvedNotificationSettings,
  setBrowserBadge,
  unlockNotificationAudio,
} from "~/lib/notifications";
import { connectPrefs, type Filters, flushPrefs, getPrefs, getStoredUnreadCompleted, type PrefsData, resolvedLanguage, sanitizeFilters, savePrefs, saveUnreadCompleted, setSidebarCollapsed, usePrefs } from "./prefs";
import { errorMessage, toast } from "./toast";

export interface OpenThread {
  summary: ThreadSummary;
  items: Item[];
  hasMore: boolean;
  seq: number;
  options: ConfigOption[];
  commands: SlashCommand[];
  usage: ThreadUsage;
  queue: QueuedMessage[];
  scrollSignal: number;
  loadingOlder: boolean;
}

export interface DraftAttachment {
  id: number;
  mimeType: string;
  data: string;
  url: string;
}

interface Draft {
  text: string;
  attachments: DraftAttachment[];
  mentioned: string[];
}

interface SendAttempt {
  id: string;
  target: string;
  restored?: boolean;
}

interface StoredDraft extends Pick<Draft, "text" | "mentioned"> {
  pending?: SendAttempt;
}

export const emptyDraft: Draft = { text: "", attachments: [], mentioned: [] };

export function newDraftKey(cwd: string | null) {
  const path = normalizePathKey(cwd);
  return path ? `new/${path}` : "new";
}

let attachmentSeq = 0;
export const nextAttachmentId = () => ++attachmentSeq;

let sideQuestionSeq = 0;

export type Route =
  | { view: "empty" }
  | { view: "thread"; threadId: string }
  | { view: "new"; projectPath: string | null; agentId: string | null }
  | { view: "settings"; section: SettingsSection };

export type SettingsSection = "general" | "threads" | "appearance" | "notifications" | "keyboard" | "agents" | "voice" | "remote" | "storage" | "about";

export const SETTINGS_SECTIONS: readonly SettingsSection[] = ["general", "threads", "appearance", "notifications", "keyboard", "agents", "voice", "remote", "storage", "about"];

export type RightDrawer =
  | { kind: "raw" }
  | { kind: "changes" }
  | { kind: "children"; parentId: string }
  | { kind: "child"; threadId: string; fromParentId?: string }
  | { kind: "preview"; cwd: string; path: string; line?: number }
  | { kind: "side" };

/** Find within the primary thread view. Opened by Ctrl+F or a search result. */
export interface ThreadFind {
  threadId: string;
  query: string;
  /** Message to land on first, from a search result. */
  target: string | null;
  /** Bumped by each open so an already open bar refocuses and selects its query. */
  focus: number;
}

export interface SideQuestion {
  id: number;
  question: string;
  /** Both stay null while the agent is answering. */
  answer: string | null;
  error: string | null;
}

export interface LightboxImage {
  src: string;
  alt?: string;
  filename?: string;
  revokeOnClose?: boolean;
}

interface State {
  connection: ConnectionStatus;
  /** A release request the server refused because the thread still has background processes. */
  detachPrompt: { threadId: string; message: string } | null;
  app: AppInfo | null;
  agents: AgentInfo[];
  agentsLoading: boolean;
  projects: Project[];
  settings: Settings | null;
  threads: Record<string, ThreadSummary>;
  threadsLoaded: boolean;
  open: Record<string, OpenThread>;
  remote: RemoteStatus | null;
  storage: StorageStatus | null;
  route: Route;
  filters: Filters;
  projectExpanded: Record<string, boolean>;
  rightDrawer: RightDrawer | null;
  lightbox: LightboxImage | null;
  paletteOpen: boolean;
  find: ThreadFind | null;
  mobileSidebarOpen: boolean;
  drafts: Record<string, Draft>;
  unconfirmedDrafts: Record<string, boolean>;
  sideQuestions: Record<string, SideQuestion[]>;
  /** Unsent text in each thread's side question box. */
  sideDrafts: Record<string, string>;
  authLost: boolean;
  /** Cursor of the newest-first list; null when everything is loaded. */
  threadsCursor: string | null;
  /** Per project: undefined = not paged yet, null = all of it loaded, string = more after this. */
  projectCursors: Record<string, string | null>;
  loadingMore: boolean;
  /** Threads that finished while the user was looking elsewhere; cleared when the thread is opened. */
  unreadCompleted: Record<string, boolean>;
  /** Read-only Git summary per working directory, fetched when a thread opens or a turn ends. */
  gitStatus: Record<string, GitStatusResult>;
  /** Read-only list of Git worktrees per working directory. */
  worktrees: Record<string, WorktreesResult>;
  voice: VoiceStatus | null;
  voiceProgress: { stage: string; downloadedBytes: number; totalBytes: number; done: boolean; error: string | null } | null;
}

export function routeFromLocation(): Route {
  const path = location.pathname.replace(/\/+$/, "");
  const query = new URLSearchParams(location.search);
  const thread = /^\/t\/(.+)$/.exec(path);
  if (thread) return { view: "thread", threadId: decodeURIComponent(thread[1]!) };
  if (path === "/new") return { view: "new", projectPath: query.get("project"), agentId: query.get("agent") };
  const settings = /^\/settings(?:\/(\w+))?$/.exec(path);
  if (settings) {
    const section = (settings[1] ?? "general") as SettingsSection;
    return { view: "settings", section: SETTINGS_SECTIONS.includes(section) ? section : "general" };
  }
  return { view: "empty" };
}

function routeToUrl(route: Route) {
  const keep = new URLSearchParams(location.search);
  for (const key of ["project", "agent"]) keep.delete(key);
  let path = "/";
  if (route.view === "thread") path = `/t/${encodeURIComponent(route.threadId)}`;
  if (route.view === "settings") path = `/settings/${route.section}`;
  if (route.view === "new") {
    path = "/new";
    if (route.projectPath) keep.set("project", route.projectPath);
    if (route.agentId) keep.set("agent", route.agentId);
  }
  const search = keep.toString();
  return `${path}${search ? `?${search}` : ""}`;
}

/** Kept by the browser rather than with the synced preferences: it changes on every thread switch,
 * and each tab would otherwise send its whole preference snapshot to the core just to record it. */
const LAST_THREAD_KEY = "verre:last-thread";
/** The thread reopened at launch until it has loaded once. */
let resumedThreadId: string | null = null;
/** Set when the app launched in a hidden window; the thread is reopened once someone looks, so a
 * login launch does not wake its agent. */
let deferredResume: string | null = null;

function storedLastThread() {
  try {
    return localStorage.getItem(LAST_THREAD_KEY);
  } catch {
    return null;
  }
}

/** A launch at the root reopens the thread this browser had open last. The fragment stays: the
 * sign-in token and pairing code are read from it after the store is created. */
function launchRoute(): Route {
  const route = routeFromLocation();
  const last = storedLastThread();
  if (route.view !== "empty" || !last) return route;
  if (document.hidden) {
    deferredResume = last;
    document.addEventListener("visibilitychange", resumeDeferred);
    return route;
  }
  resumedThreadId = last;
  const resumed: Route = { view: "thread", threadId: last };
  history.replaceState(null, "", `${routeToUrl(resumed)}${location.hash}`);
  return resumed;
}

function resumeDeferred() {
  if (document.hidden) return;
  document.removeEventListener("visibilitychange", resumeDeferred);
  const threadId = deferredResume;
  deferredResume = null;
  if (!threadId || get().route.view !== "empty") return;
  resumedThreadId = threadId;
  actions.navigate({ view: "thread", threadId }, true);
}

function rememberRoute(route: Route) {
  deferredResume = null;
  if (route.view === "settings") return;
  const threadId = route.view === "thread" ? route.threadId : null;
  if (resumedThreadId !== threadId) resumedThreadId = null;
  try {
    if (threadId) localStorage.setItem(LAST_THREAD_KEY, threadId);
    else localStorage.removeItem(LAST_THREAD_KEY);
  } catch {
    // Without persistent storage every launch starts at the start page.
  }
}

/** A thread reopened at launch that no longer exists gives way to the start page without an error. */
function abandonResume(threadId: string, error: unknown) {
  if (resumedThreadId !== threadId || !(error instanceof RpcFailure && error.code === "not_found")) return false;
  resumedThreadId = null;
  const route = get().route;
  if (route.view === "thread" && route.threadId === threadId) actions.navigate({ view: "empty" }, true);
  return true;
}

function initialDrawer(panel: string | null): RightDrawer | null {
  if (panel === "raw") return { kind: "raw" };
  if (panel === "changes") return { kind: "changes" };
  return null;
}

export const useStore = create<State>(() => ({
  connection: "connecting",
  detachPrompt: null,
  app: null,
  agents: [],
  agentsLoading: true,
  projects: [],
  settings: null,
  threads: {},
  threadsLoaded: false,
  open: {},
  remote: null,
  storage: null,
  route: launchRoute(),
  filters: sanitizeFilters(getPrefs().filters),
  projectExpanded: getPrefs().projectExpanded ?? {},
  rightDrawer: initialDrawer(new URLSearchParams(location.search).get("panel")),
  lightbox: null,
  paletteOpen: new URLSearchParams(location.search).get("palette") === "1",
  find: null,
  mobileSidebarOpen: new URLSearchParams(location.search).get("sidebar") === "1",
  drafts: {},
  unconfirmedDrafts: {},
  sideQuestions: {},
  sideDrafts: {},
  authLost: false,
  threadsCursor: null,
  projectCursors: {},
  loadingMore: false,
  unreadCompleted: getStoredUnreadCompleted(),
  gitStatus: {},
  worktrees: {},
  voice: null,
  voiceProgress: null,
}));

const set = useStore.setState;
const get = useStore.getState;

function sortItems(items: Item[]) {
  return items.sort((a, b) => a.ordinal - b.ordinal);
}

function upsertItem(items: Item[], item: Item) {
  const index = items.findIndex((existing) => existing.id === item.id);
  if (index < 0) return sortItems([...items, item]);
  const next = items.slice();
  next[index] = item;
  return next;
}

function patchOpen(threadId: string, patch: (thread: OpenThread) => Partial<OpenThread>) {
  const thread = get().open[threadId];
  if (!thread) return;
  set({ open: { ...get().open, [threadId]: { ...thread, ...patch(thread) } } });
}

const BUSY = new Set<ThreadSummary["status"]>(["running", "awaiting_input"]);
const ACTIVE_ORDER: Partial<Record<ThreadStatus, number>> = { awaiting_input: 0, error: 1, running: 2 };

export function hasUnseenFailure(thread: ThreadSummary) {
  return thread.status === "error" && !!thread.unseenFailureId;
}

export function needsThreadAttention(thread: ThreadSummary) {
  return BUSY.has(thread.status) || hasUnseenFailure(thread);
}

/** Whether a thread takes side questions right now: a resumable thread whose agent has them. */
export function canAskSide(state: Pick<State, "threads" | "open" | "agents">, threadId: string) {
  const summary = state.threads[threadId] ?? state.open[threadId]?.summary;
  return !!summary?.resumable && !!state.agents.find((agent) => agent.id === summary.agentId)?.capabilities.sideQuestion;
}

function isThreadVisible(threadId: string) {
  const route = get().route;
  return route.view === "thread" && route.threadId === threadId && !document.hidden;
}

function alertThread(thread: ThreadSummary, kind: NotificationKind, key: "notify.finished" | "notify.needsInput" | "notify.failed") {
  const { app, settings } = get();
  const notif = resolvedNotificationSettings(settings);
  if (hasSound(notif.mode)) void playNotificationChime(kind);
  if (!app || app.remoteClient || !hasPopup(notif.mode)) return;
  const lang = resolvedLanguage(usePrefs.getState().language);
  void client()
    .request("app.notify", { title: thread.title, body: translate(lang, key), threadId: thread.id })
    .catch(() => undefined);
}

function noticeCompletion(thread: ThreadSummary) {
  if (!get().threadsLoaded || thread.parent || isExcludedCodexThread(thread)) return;
  const current = get().threads[thread.id] ?? get().open[thread.id]?.summary;
  if (thread.archived || current?.archived) return;
  const notif = resolvedNotificationSettings(get().settings);
  const visible = isThreadVisible(thread.id);
  if (!visible && !get().unreadCompleted[thread.id]) {
    badgeClearedOnFocus = false;
    const unreadCompleted = { ...get().unreadCompleted, [thread.id]: true };
    set({ unreadCompleted });
    saveUnreadCompleted(unreadCompleted);
  }
  if (notif.onComplete && (!notif.backgroundOnly || !visible)) {
    alertThread(thread, "complete", "notify.finished");
  }
}

function noticeTransitions(threads: ThreadSummary[]) {
  if (!get().threadsLoaded) return;
  const notif = resolvedNotificationSettings(get().settings);
  for (const thread of threads) {
    const before = get().threads[thread.id] ?? get().open[thread.id]?.summary;
    if (!before || before.status === thread.status || thread.parent) continue;
    const visible = isThreadVisible(thread.id);
    const shouldAlert = !notif.backgroundOnly || !visible;
    if (thread.status === "awaiting_input") {
      if (notif.onInput && shouldAlert) alertThread(thread, "input", "notify.needsInput");
    } else if (hasUnseenFailure(thread)) {
      if (notif.onError && shouldAlert) alertThread(thread, "error", "notify.failed");
    }
  }
}

function clearUnread(threadId: string) {
  if (!get().unreadCompleted[threadId]) return;
  const unreadCompleted = { ...get().unreadCompleted };
  delete unreadCompleted[threadId];
  set({ unreadCompleted });
  saveUnreadCompleted(unreadCompleted);
}

let summaryVersion = 0;
const summaryUpdatedAt = new Map<string, number>();
const summaryRemovedAt = new Map<string, number>();

function mergeSummaries(threads: ThreadSummary[]) {
  threads = threads.filter((thread) => !isExcludedCodexThread(thread));
  if (threads.length === 0) return;
  noticeTransitions(threads);
  const version = ++summaryVersion;
  const next = { ...get().threads };
  const unreadCompleted = { ...get().unreadCompleted };
  let unreadChanged = false;
  for (const thread of threads) {
    next[thread.id] = thread;
    summaryUpdatedAt.set(thread.id, version);
    summaryRemovedAt.delete(thread.id);
    if (thread.archived && unreadCompleted[thread.id]) {
      delete unreadCompleted[thread.id];
      unreadChanged = true;
    }
  }
  const open = { ...get().open };
  for (const thread of threads) if (open[thread.id]) open[thread.id] = { ...open[thread.id]!, summary: thread };
  set(unreadChanged ? { threads: next, open, unreadCompleted } : { threads: next, open });
  if (unreadChanged) saveUnreadCompleted(unreadCompleted);
}

function applyThreadEvent(threadId: string, event: ThreadEvent) {
  switch (event.type) {
    case "item_added":
    case "item_updated":
      patchOpen(threadId, (thread) => ({ items: upsertItem(thread.items, event.item) }));
      if (event.item.type === "tool_call" && event.item.childThreadIds.length > 0) {
        syncMissingChildren(threadId, [event.item]);
      }
      break;
    case "text_delta":
      patchOpen(threadId, (thread) => ({
        items: thread.items.map((item) =>
          item.id === event.itemId && (item.type === "agent_message" || item.type === "reasoning")
            ? { ...item, text: item.text + event.delta }
            : item,
        ),
      }));
      break;
    case "summary": {
      const previousChildCount = get().open[threadId]?.summary.childCount ?? get().threads[threadId]?.childCount ?? 0;
      mergeSummaries([event.thread]);
      if (event.thread.childCount > previousChildCount) {
        syncMissingChildren(threadId, [], event.thread.childCount, previousChildCount);
      }
      break;
    }
    case "options":
      patchOpen(threadId, () => ({ options: event.options }));
      break;
    case "commands":
      patchOpen(threadId, () => ({ commands: event.commands }));
      break;
    case "usage":
      patchOpen(threadId, () => ({ usage: event.usage }));
      break;
    case "queue":
      patchOpen(threadId, () => ({ queue: event.messages }));
      break;
  }
}

function handleEvent(event: ServerEvent) {
  switch (event.event) {
    case "thread.event": {
      const { threadId, seq } = event.data;
      const thread = get().open[threadId];
      if (!thread || seq <= thread.seq) return;
      if (seq !== thread.seq + 1) {
        void actions.openThread(threadId, true);
        return;
      }
      patchOpen(threadId, () => ({ seq }));
      applyThreadEvent(threadId, event.data.event);
      break;
    }
    case "threads.upserted":
      mergeSummaries(event.data.threads);
      break;
    case "thread.completed":
      noticeCompletion(event.data.thread);
      break;
    case "threads.removed": {
      const version = ++summaryVersion;
      const threads = { ...get().threads };
      const unreadCompleted = { ...get().unreadCompleted };
      const sideDrafts = { ...get().sideDrafts };
      let unreadChanged = false;
      for (const id of event.data.threadIds) {
        delete threads[id];
        delete sideDrafts[id];
        summaryUpdatedAt.delete(id);
        summaryRemovedAt.set(id, version);
        if (unreadCompleted[id]) {
          delete unreadCompleted[id];
          unreadChanged = true;
        }
      }
      set(unreadChanged ? { threads, sideDrafts, unreadCompleted } : { threads, sideDrafts });
      if (unreadChanged) saveUnreadCompleted(unreadCompleted);
      break;
    }
    case "agents.updated":
      set({ agents: event.data.agents, agentsLoading: false });
      break;
    case "projects.updated":
      set({ projects: event.data.projects });
      break;
    case "remote.updated":
      set({ remote: event.data.status });
      break;
    case "storage.updated":
      actions.setStorage(event.data.status);
      break;
    case "app.navigate":
      actions.navigate({ view: "thread", threadId: event.data.threadId });
      break;
    case "voice.progress":
      set({ voiceProgress: event.data });
      if (event.data.done) void actions.refreshVoice();
      break;
    case "index.progress":
      break;
    case "app.resync":
      void loadLists().catch((error) => toast.error(errorMessage(error)));
      for (const id of Object.keys(get().open)) void actions.openThread(id, true).catch(() => undefined);
      break;
  }
}

let storageWrites = 0;
let storageRead: Promise<void> | null = null;
let storageReadAgain = false;

const FIRST_PAGE = 500;
const PROJECT_PAGE = 200;
let threadsLoadGen = 0;

async function loadThreads() {
  const generation = ++threadsLoadGen;
  const startedVersion = summaryVersion;
  const api = client();
  const listParams = rootListParams();
  const [page, active] = await Promise.all([
    api.request("threads.list", { ...listParams, limit: FIRST_PAGE }),
    api.request("threads.active", {}).catch((error: unknown) => {
      if (error instanceof RpcFailure && error.code === "not_found") return { threads: [] };
      throw error;
    }),
  ]);
  if (generation !== threadsLoadGen) return;

  const extraById = new Map<string, ThreadSummary>();
  let extraScanComplete = !listParams.sources && listParams.includeInternal && page.nextCursor === null;
  const knownIds = new Set<string>([
    ...page.threads.map((thread) => thread.id),
    ...active.threads.map((thread) => thread.id),
  ]);
  const missingUnread = new Set(
    Object.entries(get().unreadCompleted)
      .filter(([id, flag]) => flag && !knownIds.has(id) && (summaryUpdatedAt.get(id) ?? 0) <= startedVersion)
      .map(([id]) => id),
  );
  if (missingUnread.size > 0 && !extraScanComplete) {
    let cursor: string | undefined;
    for (let pages = 0; pages < 4 && missingUnread.size > 0; pages++) {
      const scan = await api
        .request("threads.list", {
          includeArchived: true,
          includeChildren: false,
          includeInternal: true,
          limit: FIRST_PAGE,
          ...(cursor ? { cursor } : {}),
        })
        .catch(() => null);
      if (generation !== threadsLoadGen) return;
      if (!scan) break;
      for (const thread of scan.threads) {
        if (missingUnread.delete(thread.id)) extraById.set(thread.id, thread);
      }
      if (!scan.nextCursor) {
        extraScanComplete = true;
        break;
      }
      cursor = scan.nextCursor;
    }
  }

  const latest = get().threads;
  const open = get().open;
  const removedDuringLoad = (id: string) => (summaryRemovedAt.get(id) ?? 0) > startedVersion;
  const keepNewer = (thread: ThreadSummary) =>
    (summaryUpdatedAt.get(thread.id) ?? 0) > startedVersion && latest[thread.id] ? latest[thread.id]! : thread;

  const map: Record<string, ThreadSummary> = {};
  for (const thread of Object.values(latest)) if (thread.parent && open[thread.parent.threadId]) map[thread.id] = thread;
  const inProgress = (thread: ThreadSummary) => !thread.parent && (needsThreadAttention(thread) || thread.live);
  for (const thread of Object.values(latest)) if (inProgress(thread)) map[thread.id] = thread;
  for (const { summary } of Object.values(open)) if (inProgress(summary) && !removedDuringLoad(summary.id)) map[summary.id] ??= keepNewer(summary);
  for (const thread of page.threads) if (!isExcludedCodexThread(thread) && !removedDuringLoad(thread.id)) map[thread.id] = keepNewer(thread);
  for (const thread of active.threads) if (!isExcludedCodexThread(thread) && !removedDuringLoad(thread.id)) map[thread.id] ??= keepNewer(thread);
  for (const [id, ver] of summaryUpdatedAt) {
    if (ver > startedVersion && latest[id] && !removedDuringLoad(id)) map[id] = latest[id]!;
  }

  const unreadCompleted = { ...get().unreadCompleted };
  let unreadChanged = false;
  for (const [id, flag] of Object.entries(unreadCompleted)) {
    if (!flag) continue;
    const verified = map[id] ?? (extraById.has(id) ? keepNewer(extraById.get(id)!) : undefined);
    if (verified) {
      if (verified.archived || verified.parent || isExcludedCodexThread(verified)) {
        delete unreadCompleted[id];
        unreadChanged = true;
      } else {
        map[id] ??= verified;
      }
    } else if (extraScanComplete || removedDuringLoad(id)) {
      delete unreadCompleted[id];
      unreadChanged = true;
    } else if (latest[id] && !latest[id]!.archived) {
      map[id] ??= latest[id]!;
    }
  }
  set({
    threads: map,
    threadsLoaded: true,
    threadsCursor: page.nextCursor,
    projectCursors: {},
    ...(unreadChanged ? { unreadCompleted } : {}),
  });
  if (unreadChanged) saveUnreadCompleted(unreadCompleted);
}

let agentsInflight: Promise<AgentInfo[]> | null = null;

function fetchAgents(refresh: boolean): Promise<AgentInfo[]> {
  if (!refresh && agentsInflight) return agentsInflight;
  set({ agentsLoading: true });
  const promise = client()
    .request(refresh ? "agents.refresh" : "agents.list", {})
    .then(({ agents }) => {
      set({ agents, agentsLoading: false });
      return agents;
    })
    .finally(() => {
      if (agentsInflight === promise) agentsInflight = null;
      set({ agentsLoading: false });
    });
  if (!refresh) agentsInflight = promise;
  return promise;
}

async function loadLists() {
  const api = client();
  void fetchAgents(false).catch((error) => toast.error(errorMessage(error)));
  const [projects, settings, voice] = await Promise.all([
    api.request("projects.list", {}),
    api.request("settings.get", {}).catch(() => null),
    api.request("voice.status", {}).catch(() => null),
  ]);
  set({ projects: projects.projects, ...(settings ? { settings } : {}), ...(voice ? { voice } : {}) });
  await loadThreads();
}

export function isCatalogStub(thread: Pick<ThreadSummary, "origin">) {
  return !!thread.origin?.startsWith("Codex desktop catalog (");
}

export function isActiveRootThread(
  thread: ThreadSummary,
  filters: Pick<Filters, "showArchived" | "showInternal">,
  unreadCompleted: Record<string, boolean> = get().unreadCompleted,
) {
  return (
    !thread.parent &&
    (needsThreadAttention(thread) || !!unreadCompleted[thread.id]) &&
    !isCatalogStub(thread) &&
    (BUSY.has(thread.status) || filters.showArchived || !thread.archived) &&
    (thread.live || !thread.internal || filters.showInternal)
  );
}

export function compareActive(a: ThreadSummary, b: ThreadSummary) {
  return (ACTIVE_ORDER[a.status] ?? 9) - (ACTIVE_ORDER[b.status] ?? 9) || b.updatedAt - a.updatedAt;
}

export function isExcludedCodexThread(thread: Pick<ThreadSummary, "agentId" | "origin" | "source">) {
  return thread.agentId === "codex" && (
    thread.source === "cloud" ||
    thread.origin === "chatgpt" ||
    thread.origin === "Codex desktop catalog (cloud)" ||
    thread.origin === "Codex desktop catalog (remote)"
  );
}

/** Sidebar lists hold root threads only, so child sessions never eat into a page. */
function rootListParams() {
  const { showInternal, sources } = get().filters;
  return {
    includeArchived: true,
    includeChildren: false,
    includeInternal: showInternal,
    ...(sources.length > 0 ? { sources } : {}),
  };
}

const childrenInflight = new Map<string, Promise<ThreadSummary[]>>();
const childrenReload = new Set<string>();
const missingChildrenFetched = new Map<string, Set<string>>();

function loadChildren(threadId: string): Promise<ThreadSummary[]> {
  const existing = childrenInflight.get(threadId);
  if (existing) {
    childrenReload.add(threadId);
    return existing;
  }
  const run = async (): Promise<ThreadSummary[]> => {
    let latest: ThreadSummary[] = [];
    for (;;) {
      childrenReload.delete(threadId);
      const page = await client().request("threads.list", {
        parentId: threadId,
        includeChildren: true,
        includeInternal: true,
        includeArchived: true,
        limit: 100,
      });
      latest = page.threads.filter((thread) => !isExcludedCodexThread(thread));
      mergeSummaries(latest);
      if (!childrenReload.has(threadId)) return latest;
    }
  };
  const promise = run().finally(() => {
    childrenReload.delete(threadId);
    if (childrenInflight.get(threadId) === promise) childrenInflight.delete(threadId);
  });
  childrenInflight.set(threadId, promise);
  return promise;
}

function syncMissingChildren(
  parentId: string,
  items: readonly Item[],
  childCount?: number,
  previousChildCount?: number,
) {
  const threads = get().threads;
  const attempted = missingChildrenFetched.get(parentId);
  const missing: string[] = [];
  for (const item of items) {
    if (item.type !== "tool_call") continue;
    for (const childId of item.childThreadIds) {
      if (!threads[childId] && !attempted?.has(childId)) missing.push(childId);
    }
  }
  const countGrew =
    childCount !== undefined &&
    childCount > (previousChildCount ?? 0) &&
    Object.values(threads).filter((thread) => thread.parent?.threadId === parentId).length < childCount;
  if (missing.length === 0 && !countGrew) return;
  if (missing.length > 0) {
    const tracked = attempted ?? new Set<string>();
    for (const id of missing) tracked.add(id);
    missingChildrenFetched.set(parentId, tracked);
  }
  void loadChildren(parentId)
    .then(() => {
      const current = get().threads;
      const tracked = missingChildrenFetched.get(parentId);
      if (!tracked) return;
      for (const id of missing) if (current[id]) tracked.delete(id);
      if (tracked.size === 0) missingChildrenFetched.delete(parentId);
    })
    .catch(() => {
      const tracked = missingChildrenFetched.get(parentId);
      if (!tracked) return;
      for (const id of missing) tracked.delete(id);
      if (tracked.size === 0) missingChildrenFetched.delete(parentId);
    });
}

let prefsLoaded = false;
let prefsLoading: Promise<void> | undefined;

async function loadPrefs() {
  const api = client();
  const remote = await api
    .request("prefs.get", {})
    .then(({ prefs }) => (prefs && typeof prefs === "object" && !Array.isArray(prefs) ? (prefs as PrefsData) : null))
    .catch(() => undefined);
  if (remote === undefined) return;
  const prefs = connectPrefs(remote, (prefs) => api.request("prefs.set", { prefs: prefs as never }));
  set({
    projectExpanded: prefs.projectExpanded ?? get().projectExpanded,
    filters: sanitizeFilters(prefs.filters),
    unreadCompleted: { ...getStoredUnreadCompleted(), ...get().unreadCompleted },
  });
  prefsLoaded = true;
}

async function syncLists() {
  if (prefsLoaded) {
    flushPrefs();
  } else {
    prefsLoading ??= loadPrefs().finally(() => { prefsLoading = undefined; });
    await prefsLoading;
  }
  if (get().connection === "open") await loadLists();
}

let started = false;
let badgeClearedOnFocus = false;
let lastBadgeCount: number | null = null;

function syncBadge() {
  const { app, threads, unreadCompleted, settings, connection } = get();
  if (!app) return;
  const notif = resolvedNotificationSettings(settings);
  const effectiveUnread = notif.badgeClear === "on_window_focus" && badgeClearedOnFocus ? {} : unreadCompleted;
  const count = computeBadgeCount(threads, effectiveUnread, notif);
  if (lastBadgeCount === count) return;
  lastBadgeCount = count;
  if (!app.remoteClient && connection === "open") {
    void client().request("app.setBadge", { count }).catch(() => undefined);
  } else {
    setBrowserBadge(count);
  }
}

export function startSync() {
  if (started) return;
  started = true;
  useStore.subscribe(syncBadge);
  useStore.subscribe((state, previous) => {
    if (state.route !== previous.route) rememberRoute(state.route);
  });
  if (get().route.view === "thread") rememberRoute(get().route);
  const unlock = () => unlockNotificationAudio();
  window.addEventListener("pointerdown", unlock, { once: true, passive: true });
  window.addEventListener("keydown", unlock, { once: true, passive: true });
  const api = client();
  api.onEvent(handleEvent);
  api.onStatus((status, { info, reconnected }) => {
    const drafts = info && !get().app ? restoreDrafts(info.remoteClient) : undefined;
    set({ connection: status, ...(info ? { app: info } : {}), ...(drafts ? { drafts } : {}) });
    if (status === "closed") {
      authApi()
        .session()
        .then((session) => {
          if (session !== null) return;
          if (get().app?.remoteClient) {
            draftStorageKey = null;
            draftStorageLocal = false;
            sendAttempts.clear();
            set({ authLost: true, drafts: {}, unconfirmedDrafts: {}, sideDrafts: {} });
          } else {
            set({ authLost: true });
          }
        })
        .catch(() => undefined);
    }
    if (status !== "open") return;
    reportPresence();
    if (info?.remoteClient) void syncPush(resolvedLanguage(usePrefs.getState().language)).catch(() => undefined);
    lastBadgeCount = null;
    syncBadge();
    void syncLists().catch((error) => toast.error(errorMessage(error)));
    if (!reconnected) return;
    void actions.refreshStorage().catch(() => undefined);
    for (const id of Object.keys(get().open)) void actions.openThread(id, true).catch(() => undefined);
  });
  api.start();
  window.addEventListener("popstate", (event) => {
    const idx = typeof event.state?.verreNav === "number" ? event.state.verreNav : null;
    if (idx !== null && idx >= 0) {
      navIndex = idx;
      if (idx > navMax) setNavMax(idx);
    } else {
      navIndex = 0;
      setNavMax(0);
    }
    const route = routeFromLocation();
    set(routePatch(route));
    if (route.view === "thread") clearUnread(route.threadId);
  });
  const seen = () => {
    if (document.hidden) return;
    const notif = resolvedNotificationSettings(get().settings);
    if (notif.badgeClear === "on_window_focus") {
      if (!badgeClearedOnFocus) {
        badgeClearedOnFocus = true;
        syncBadge();
      }
    }
    const route = get().route;
    if (route.view === "thread") clearUnread(route.threadId);
  };
  document.addEventListener("visibilitychange", seen);
  document.addEventListener("visibilitychange", reportPresence);
  let hidden = getDesktopChrome().hidden;
  subscribeDesktopChrome(() => {
    if (getDesktopChrome().hidden === hidden) return;
    hidden = getDesktopChrome().hidden;
    reportPresence();
  });
  window.addEventListener("focus", seen);
  navigator.serviceWorker?.addEventListener("message", (event: MessageEvent) => {
    const data = event.data as { type?: unknown; threadId?: unknown } | null;
    if (data?.type === "verre:open-thread" && typeof data.threadId === "string") {
      actions.navigate({ view: "thread", threadId: data.threadId });
    }
  });
  let language = usePrefs.getState().language;
  usePrefs.subscribe((state) => {
    if (state.language === language) return;
    language = state.language;
    if (get().app?.remoteClient && get().connection === "open") {
      void syncPush(resolvedLanguage(language)).catch(() => undefined);
    }
  });
}

/** Tells the core whether this page is on screen; background refreshes wait for one that is. */
function reportPresence() {
  if (get().connection !== "open") return;
  void client()
    .request("app.presence", { visible: document.visibilityState === "visible" && !getDesktopChrome().hidden })
    .catch(() => undefined);
}

/** What else changes when the route does: child drawers and find belong to the thread they were opened on. */
function routePatch(route: Route): Partial<State> {
  const find = get().find;
  return {
    route,
    mobileSidebarOpen: false,
    ...(leavesChildDrawer(get().route, route) ? { rightDrawer: null } : {}),
    ...(find && (route.view !== "thread" || route.threadId !== find.threadId) ? { find: null } : {}),
  };
}

function leavesChildDrawer(from: Route, to: Route) {
  const kind = get().rightDrawer?.kind;
  if (kind !== "child" && kind !== "children" && kind !== "side") return false;
  return from.view !== to.view || (from.view === "thread" && to.view === "thread" && from.threadId !== to.threadId);
}

const gitInflight = new Map<string, Promise<GitStatusResult | null>>();
const worktreeInflight = new Map<string, Promise<WorktreesResult | null>>();

function applySnapshot(threadId: string, result: ThreadOpenResult) {
  generations.set(threadId, (generations.get(threadId) ?? 0) + 1);
  const previous = get().open[threadId];
  set({
    open: {
      ...get().open,
      [threadId]: {
        summary: result.thread,
        items: sortItems(result.items),
        hasMore: result.hasMore,
        seq: result.seq,
        options: result.options,
        commands: result.commands,
        usage: result.usage,
        queue: result.queue ?? [],
        scrollSignal: (previous?.scrollSignal ?? 0) + 1,
        loadingOlder: false,
      },
    },
    threads: { ...get().threads, [threadId]: result.thread },
  });
  missingChildrenFetched.delete(threadId);
  if (result.thread.childCount > 0) {
    void loadChildren(threadId).catch(() => undefined);
  } else {
    syncMissingChildren(threadId, result.items);
  }
}

function threadCwd(threadId: string) {
  return get().open[threadId]?.summary.cwd ?? get().threads[threadId]?.cwd ?? null;
}

/** Root threads in sidebar order — the Active list (same rule as the sidebar) first, then newest
 * restricted to what the sidebar would list. Backs Alt+Arrow cycling and Alt+1..9 jumps. */
function sidebarOrder() {
  const { threads, filters, projects, settings } = get();
  const prefs = usePrefs.getState();
  const hidden = hiddenProjectKeys(projects);
  const disabled = (agentId: string) =>
    prefs.hideDisabledAgentHistory && settings?.agents[agentId]?.enabled === false && !filters.agentIds.includes(agentId);
  const listed = Object.values(threads)
    .filter(
      (thread) =>
        !thread.parent &&
        !needsThreadAttention(thread) &&
        !get().unreadCompleted[thread.id] &&
        (prefs.sidebarScope === "all" || thread.source === "verre") &&
        (filters.showArchived || !thread.archived) &&
        (filters.agentIds.length === 0 || filters.agentIds.includes(thread.agentId)) &&
        (filters.sources.length === 0 || filters.sources.includes(thread.source)) &&
        (!thread.internal || filters.showInternal || filters.sources.includes("exec")) &&
        (!isCatalogStub(thread) || filters.showInternal) &&
        (filters.showHidden || !hidden.has(normalizePathKey(thread.cwd))) &&
        !disabled(thread.agentId),
    )
    .sort((a, b) => b.updatedAt - a.updatedAt);
  return [...activeThreads(), ...listed];
}

function activeThreads() {
  const { threads, filters } = get();
  return Object.values(threads)
    .filter((thread) => isActiveRootThread(thread, filters))
    .sort(compareActive);
}

const opening = new Map<string, Promise<void>>();
const refs = new Map<string, number>();
const sendAttempts = new Map<string, SendAttempt>();
let draftStorageKey: string | null = null;
let draftStorageLocal = false;

const LOCAL_DRAFTS_KEY = "verre:drafts";
const MAX_LOCAL_DRAFTS = 50;
const MAX_LOCAL_DRAFT_BYTES = 65_536;
const MAX_LOCAL_DRAFTS_TOTAL_BYTES = 262_144;
const utf8Bytes = (text: string) => new TextEncoder().encode(text).length;

function pendingDraftKey(key: string, pending: StoredDraft["pending"]) {
  if (key !== "new" || !pending) return key;
  try {
    const target = JSON.parse(pending.target);
    return Array.isArray(target) && typeof target[1] === "string" ? newDraftKey(target[1]) : key;
  } catch {
    return key;
  }
}

function restoreDrafts(remote: boolean) {
  draftStorageLocal = !remote;
  draftStorageKey = remote ? pairedDraftStorageKey(getSession()) : null;
  if (!remote) return restoreLocalDrafts();
  if (!draftStorageKey) return undefined;
  const drafts = new Map(Object.entries(get().drafts));
  try {
    const stored = JSON.parse(sessionStorage.getItem(draftStorageKey) ?? "{}") as Record<string, StoredDraft>;
    for (const [storedKey, draft] of Object.entries(stored)) {
      const key = pendingDraftKey(storedKey, draft?.pending);
      if (!draft || typeof draft.text !== "string" || !draft.text || drafts.has(key)) continue;
      const mentioned = Array.isArray(draft.mentioned)
        ? draft.mentioned.filter((path) => typeof path === "string")
        : [];
      drafts.set(key, { text: draft.text, mentioned, attachments: [] });
      if (typeof draft.pending?.id === "string" && typeof draft.pending.target === "string") {
        sendAttempts.set(key, { ...draft.pending, restored: true });
      }
    }
  } catch {
    return undefined;
  }
  return Object.fromEntries(drafts);
}

function restoreLocalDrafts() {
  const drafts = new Map(Object.entries(get().drafts));
  try {
    const stored = JSON.parse(localStorage.getItem(LOCAL_DRAFTS_KEY) ?? "{}") as Record<string, StoredDraft>;
    let totalBytes = 2;
    let count = 0;
    for (const [key, draft] of Object.entries(stored)) {
      if (count >= MAX_LOCAL_DRAFTS) break;
      if (!draft || typeof draft.text !== "string" || !draft.text || drafts.has(key)) continue;
      const mentioned = Array.isArray(draft.mentioned)
        ? draft.mentioned.filter((path) => typeof path === "string")
        : [];
      const entryBytes = utf8Bytes(JSON.stringify(key)) + utf8Bytes(JSON.stringify({ text: draft.text, mentioned })) + 2;
      if (entryBytes > MAX_LOCAL_DRAFT_BYTES || totalBytes + entryBytes > MAX_LOCAL_DRAFTS_TOTAL_BYTES) continue;
      totalBytes += entryBytes;
      count += 1;
      drafts.set(key, { text: draft.text, mentioned, attachments: [] });
    }
  } catch {
    return undefined;
  }
  return Object.fromEntries(drafts);
}

function persistDrafts(changedKey: string, movedFrom?: string) {
  if (draftStorageKey) {
    const stored = Object.entries(get().drafts).filter(([, draft]) => draft.text).map(([key, draft]) => [
      key,
      { text: draft.text, mentioned: draft.mentioned, pending: sendAttempts.get(key) },
    ]);
    try {
      if (stored.length) sessionStorage.setItem(draftStorageKey, JSON.stringify(Object.fromEntries(stored)));
      else sessionStorage.removeItem(draftStorageKey);
    } catch {
      try {
        sessionStorage.removeItem(draftStorageKey);
      } catch {
        return;
      }
    }
    return;
  }
  if (!draftStorageLocal) return;
  const merged = new Map<string, Pick<StoredDraft, "text" | "mentioned">>();
  try {
    const existing = JSON.parse(localStorage.getItem(LOCAL_DRAFTS_KEY) ?? "{}") as Record<string, StoredDraft>;
    for (const [key, entry] of Object.entries(existing)) {
      if (!entry || typeof entry.text !== "string" || !entry.text) continue;
      const mentioned = Array.isArray(entry.mentioned)
        ? entry.mentioned.filter((path) => typeof path === "string")
        : [];
      merged.set(key, { text: entry.text, mentioned });
    }
  } catch {
    // Ignore malformed prior storage.
  }
  const draft = get().drafts[changedKey];
  if (movedFrom && merged.get(movedFrom)?.text === draft?.text) merged.delete(movedFrom);
  if (draft?.text) {
    const candidate = { text: draft.text, mentioned: draft.mentioned };
    const candidateBytes = utf8Bytes(JSON.stringify(changedKey)) + utf8Bytes(JSON.stringify(candidate)) + 2;
    merged.delete(changedKey);
    if (candidateBytes <= MAX_LOCAL_DRAFT_BYTES) merged.set(changedKey, candidate);
  } else {
    merged.delete(changedKey);
  }
  // Keep the most recently updated drafts within the full serialized UTF-8 byte cap.
  const ordered = [...merged.entries()].reverse();
  const kept: [string, Pick<StoredDraft, "text" | "mentioned">][] = [];
  let serializedBytes = 2;
  for (const [key, value] of ordered) {
    if (kept.length >= MAX_LOCAL_DRAFTS) break;
    const entryBytes = utf8Bytes(JSON.stringify(key)) + utf8Bytes(JSON.stringify(value)) + 2;
    if (entryBytes > MAX_LOCAL_DRAFT_BYTES) continue;
    if (serializedBytes + entryBytes > MAX_LOCAL_DRAFTS_TOTAL_BYTES) continue;
    serializedBytes += entryBytes;
    kept.push([key, value]);
  }
  kept.reverse();
  try {
    if (kept.length) localStorage.setItem(LOCAL_DRAFTS_KEY, JSON.stringify(Object.fromEntries(kept)));
    else localStorage.removeItem(LOCAL_DRAFTS_KEY);
  } catch {
    // Storage full or unavailable; keep drafts in memory.
  }
}

async function submitDraft<T>(
  key: string,
  target: string,
  request: (receipt: { clientMessageId: string; recoverOnly?: boolean }) => Promise<T>,
): Promise<T> {
  const previous = sendAttempts.get(key);
  const recoverOnly = previous && (previous.restored || previous.target === target);
  const attempt = recoverOnly ? previous : { id: randomId(), target };
  sendAttempts.set(key, attempt);
  persistDrafts(key);
  let uncertain = false;
  let deliveryUnknown = false;
  try {
    const result = await request({ clientMessageId: attempt.id, ...(recoverOnly ? { recoverOnly } : {}) });
    if (get().unconfirmedDrafts[key]) {
      const unconfirmedDrafts = { ...get().unconfirmedDrafts };
      delete unconfirmedDrafts[key];
      set({ unconfirmedDrafts });
    }
    return result;
  } catch (error) {
    if (error instanceof RpcFailure) {
      uncertain = error.code === "disconnected" || error.code === "delivery_unknown";
      if (error.code === "delivery_unknown") {
        deliveryUnknown = true;
        set({ unconfirmedDrafts: { ...get().unconfirmedDrafts, [key]: true } });
        const lang = resolvedLanguage(usePrefs.getState().language);
        throw new RpcFailure(error.code, translate(lang, "composer.deliveryUnknown"));
      }
    }
    throw error;
  } finally {
    if (!deliveryUnknown && get().unconfirmedDrafts[key] && !uncertain) {
      const unconfirmedDrafts = { ...get().unconfirmedDrafts };
      delete unconfirmedDrafts[key];
      set({ unconfirmedDrafts });
    }
    if (!uncertain && sendAttempts.get(key) === attempt) {
      sendAttempts.delete(key);
      persistDrafts(key);
    }
  }
}
/** Each threads.open gets a generation; a late answer to an older request is dropped. */
const generations = new Map<string, number>();
/** Views left while the thread was still loading; close its subscription once the open lands. */
const closeAfterOpen = new Set<string>();

/** Browser history is the single source of truth; these bounds keep Back/Forward inside Verre. */
const NAV_MAX_KEY = "verre:nav-max";
let navIndex = typeof history.state?.verreNav === "number" && history.state.verreNav >= 0 ? history.state.verreNav : 0;
let navMax = (() => {
  try {
    const saved = Number(sessionStorage.getItem(NAV_MAX_KEY));
    if (Number.isInteger(saved) && saved >= navIndex) return saved;
  } catch {
    // Ignore storage errors.
  }
  return navIndex;
})();
function setNavMax(next: number) {
  navMax = next;
  try {
    sessionStorage.setItem(NAV_MAX_KEY, String(next));
  } catch {
    // Ignore storage errors.
  }
}
if (typeof history.state?.verreNav !== "number") {
  history.replaceState({ ...(history.state ?? {}), verreNav: navIndex }, "", `${location.pathname}${location.search}${location.hash}`);
  setNavMax(navIndex);
}

const cancellingQueue = new Set<string>();

function applyNavigatedRoute(route: Route) {
  set(routePatch(route));
  if (route.view === "thread") clearUnread(route.threadId);
}

export const actions = {
  navigate(route: Route, replace = false) {
    const url = routeToUrl(route);
    const currentUrl = `${location.pathname}${location.search}`;
    if (replace) {
      history.replaceState({ verreNav: navIndex }, "", url);
    } else if (url !== currentUrl) {
      navIndex += 1;
      setNavMax(navIndex);
      history.pushState({ verreNav: navIndex }, "", url);
    }
    applyNavigatedRoute(route);
  },

  canGoBack() {
    return navIndex > 0;
  },

  canGoForward() {
    return navIndex < navMax;
  },

  goBack() {
    if (navIndex <= 0) return false;
    history.back();
    return true;
  },

  goForward() {
    if (navIndex >= navMax) return false;
    history.forward();
    return true;
  },

  openLightbox(image: LightboxImage) {
    const previous = get().lightbox;
    if (previous?.revokeOnClose && previous.src !== image.src) URL.revokeObjectURL(previous.src);
    set({ lightbox: image });
  },

  closeLightbox() {
    const previous = get().lightbox;
    if (previous?.revokeOnClose) URL.revokeObjectURL(previous.src);
    set({ lightbox: null });
  },

  /** Alt+ArrowUp/Down: previous/next sidebar-listed thread (Active first, then recent). */
  cycleThread(delta: 1 | -1) {
    const order = sidebarOrder();
    if (order.length === 0) return;
    const route = get().route;
    const current = route.view === "thread" ? order.findIndex((thread) => thread.id === route.threadId) : -1;
    const next = order[(current + delta + order.length) % order.length]!;
    if (route.view !== "thread" || next.id !== route.threadId) actions.navigate({ view: "thread", threadId: next.id });
  },

  /** Alt+1..9: jump straight to the nth Active (awaiting_input/error/running) thread. */
  jumpToActive(index: number) {
    const thread = activeThreads()[index];
    if (thread) actions.navigate({ view: "thread", threadId: thread.id });
  },

  openRawDrawer() {
    set({ rightDrawer: { kind: "raw" } });
  },

  openChangesDrawer() {
    set({ rightDrawer: { kind: "changes" } });
  },

  toggleChangesDrawer() {
    set({ rightDrawer: get().rightDrawer?.kind === "changes" ? null : { kind: "changes" } });
  },

  openChildrenDrawer(parentId: string) {
    set({ rightDrawer: { kind: "children", parentId } });
    void loadChildren(parentId).catch(() => undefined);
  },

  openChildDrawer(threadId: string, fromParentId?: string) {
    set({ rightDrawer: fromParentId ? { kind: "child", threadId, fromParentId } : { kind: "child", threadId } });
  },

  /** Every session linked to a parent, including ones no tool call points at. */
  fetchChildren(parentId: string): Promise<ThreadSummary[]> {
    return loadChildren(parentId);
  },

  toggleSidebar() {
    setSidebarCollapsed(!usePrefs.getState().sidebarCollapsed);
  },

  markSeen(threadId: string) {
    clearUnread(threadId);
  },

  restoreUnread(threadId: string) {
    const thread = get().threads[threadId];
    if (!thread || thread.archived || thread.parent || isThreadVisible(threadId) || get().unreadCompleted[threadId]) return;
    badgeClearedOnFocus = false;
    const unreadCompleted = { ...get().unreadCompleted, [threadId]: true };
    set({ unreadCompleted });
    saveUnreadCompleted(unreadCompleted);
  },

  closeDrawer() {
    set({ rightDrawer: null });
  },

  toggleRawDrawer() {
    set({ rightDrawer: get().rightDrawer?.kind === "raw" ? null : { kind: "raw" } });
  },

  openThread(threadId: string, force = false): Promise<void> {
    if (!force && get().open[threadId]) return Promise.resolve();
    const inflight = opening.get(threadId);
    if (inflight && !force) return inflight;
    const generation = (generations.get(threadId) ?? 0) + 1;
    generations.set(threadId, generation);
    const promise = client()
      .request("threads.open", { threadId, limit: 200 })
      .then((result) => {
        if (generations.get(threadId) !== generation) return;
        if (resumedThreadId === threadId) resumedThreadId = null;
        if (closeAfterOpen.has(threadId)) {
          closeAfterOpen.delete(threadId);
          void client().request("threads.close", { threadId }).catch(() => undefined);
          return;
        }
        set({
          open: {
            ...get().open,
            [threadId]: {
              summary: result.thread,
              items: sortItems(result.items),
              hasMore: result.hasMore,
              seq: result.seq,
              options: result.options,
              commands: result.commands,
              usage: result.usage,
              queue: result.queue ?? [],
              scrollSignal: get().open[threadId]?.scrollSignal ?? 0,
              loadingOlder: false,
            },
          },
          threads: { ...get().threads, [threadId]: result.thread },
        });
        missingChildrenFetched.delete(threadId);
        if (result.thread.childCount > 0) {
          void loadChildren(threadId).catch(() => undefined);
        } else {
          syncMissingChildren(threadId, result.items);
        }
      })
      .catch((error) => {
        if (generations.get(threadId) !== generation || !abandonResume(threadId, error)) toast.error(errorMessage(error));
        throw error;
      })
      .finally(() => {
        if (opening.get(threadId) === promise) opening.delete(threadId);
      });
    opening.set(threadId, promise);
    return promise;
  },

  /** Keeps a thread open while at least one view shows it. */
  retain(threadId: string) {
    refs.set(threadId, (refs.get(threadId) ?? 0) + 1);
    closeAfterOpen.delete(threadId);
    void actions.openThread(threadId).catch(() => undefined);
  },

  release(threadId: string) {
    const count = (refs.get(threadId) ?? 1) - 1;
    if (count > 0) {
      refs.set(threadId, count);
      return;
    }
    refs.delete(threadId);
    setTimeout(() => {
      if (!refs.has(threadId)) actions.closeThread(threadId);
    }, 0);
  },

  closeThread(threadId: string) {
    if (opening.has(threadId)) {
      closeAfterOpen.add(threadId);
      return;
    }
    if (!get().open[threadId]) return;
    const open = { ...get().open };
    delete open[threadId];
    missingChildrenFetched.delete(threadId);
    set({ open });
    void client().request("threads.close", { threadId }).catch(() => undefined);
  },

  /** Fetches the previous page of items. A page that answers a thread reopened since is dropped. */
  async loadOlder(threadId: string): Promise<"loaded" | "failed" | "skipped"> {
    const thread = get().open[threadId];
    if (!thread || !thread.hasMore || thread.loadingOlder) return "skipped";
    const before = thread.items[0]?.ordinal ?? Number.MAX_SAFE_INTEGER;
    const generation = generations.get(threadId);
    patchOpen(threadId, () => ({ loadingOlder: true }));
    try {
      const result = await client().request("threads.items", { threadId, before, limit: 200 });
      if (generations.get(threadId) !== generation) {
        patchOpen(threadId, () => ({ loadingOlder: false }));
        return "skipped";
      }
      patchOpen(threadId, (current) => {
        const known = new Set(current.items.map((item) => item.id));
        return {
          items: sortItems([...result.items.filter((item) => !known.has(item.id)), ...current.items]),
          hasMore: result.hasMore,
          loadingOlder: false,
        };
      });
      syncMissingChildren(threadId, result.items);
      return "loaded";
    } catch (error) {
      patchOpen(threadId, () => ({ loadingOlder: false }));
      toast.error(errorMessage(error));
      return "failed";
    }
  },

  /** Loads older pages until the item at `ordinal` is loaded or the history ends. */
  async loadThrough(threadId: string, ordinal: number) {
    const generation = generations.get(threadId);
    for (;;) {
      const thread = get().open[threadId];
      const first = thread?.items[0]?.ordinal;
      if (!thread || first === undefined || first <= ordinal || !thread.hasMore) return;
      const result = await client().request("threads.items", {
        threadId,
        before: first,
        limit: Math.min(2000, first - ordinal + 40),
      });
      if (generations.get(threadId) !== generation) return;
      patchOpen(threadId, (current) => {
        const known = new Set(current.items.map((item) => item.id));
        return {
          items: sortItems([...result.items.filter((item) => !known.has(item.id)), ...current.items]),
          hasMore: result.hasMore,
        };
      });
      syncMissingChildren(threadId, result.items);
      if (result.items.length === 0) return;
    }
  },

  openFind(threadId: string, query?: string, target: string | null = null) {
    const current = get().find;
    const kept = current?.threadId === threadId ? current.query : "";
    set({ find: { threadId, query: query ?? kept, target, focus: (current?.focus ?? 0) + 1 } });
  },

  setFindQuery(query: string) {
    const current = get().find;
    if (current) set({ find: { ...current, query, target: null } });
  },

  closeFind() {
    if (get().find) set({ find: null });
  },

  async send(threadId: string, content: ContentBlock[]) {
    patchOpen(threadId, (thread) => ({ scrollSignal: thread.scrollSignal + 1 }));
    await submitDraft(threadId, threadId, (receipt) =>
      client().request("threads.send", { threadId, content, ...receipt }),
    );
  },

  async forkThread(threadId: string, turnId?: string) {
    try {
      const result = await client().request("threads.fork", { threadId, ...(turnId ? { turnId } : {}) });
      set({ threads: { ...get().threads, [result.thread.id]: result.thread } });
      actions.navigate({ view: "thread", threadId: result.thread.id });
    } catch (error) {
      toast.error(errorMessage(error));
    }
  },

  async cancelQueued(threadId: string, queueId: string) {
    const inflightKey = `${threadId}\n${queueId}`;
    if (cancellingQueue.has(inflightKey)) return;
    cancellingQueue.add(inflightKey);
    try {
      const { cancelled } = await client().request("threads.cancelQueued", { threadId, queueId });
      if (cancelled && cancelled.content.length > 0) {
        actions.restoreDraft(threadId, cancelled.content);
        requestAnimationFrame(() => {
          const area = document.querySelector<HTMLTextAreaElement>(`textarea[data-composer="${CSS.escape(threadId)}"]`);
          if (area && !area.disabled) {
            area.focus();
            area.setSelectionRange(area.value.length, area.value.length);
          }
        });
      }
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      cancellingQueue.delete(inflightKey);
    }
  },

  async start(agentId: string, cwd: string, content: ContentBlock[], options: Record<string, string>) {
    const target = JSON.stringify([agentId, cwd, Object.entries(options).sort()]);
    const key = newDraftKey(cwd);
    const { thread } = await submitDraft(key, target, (receipt) =>
      client().request("threads.start", { agentId, cwd, content, options, ...receipt }),
    );
    mergeSummaries([thread]);
    const route = get().route;
    if (route.view === "new" && newDraftKey(route.projectPath) === key) {
      actions.navigate({ view: "thread", threadId: thread.id });
    } else if (!refs.has(thread.id) && !opening.has(thread.id) && !get().open[thread.id]) {
      void client().request("threads.close", { threadId: thread.id }).catch(() => undefined);
    }
    return thread;
  },

  async interrupt(threadId: string) {
    await client().request("threads.interrupt", { threadId }).catch((error) => toast.error(errorMessage(error)));
  },

  async respond(threadId: string, requestId: string, resolution: RequestResolution) {
    await client()
      .request("threads.respond", { threadId, requestId, resolution })
      .catch((error) => toast.error(errorMessage(error)));
  },

  async setOption(threadId: string, optionId: string, value: string) {
    patchOpen(threadId, (thread) => ({
      options: thread.options.map((option) => (option.id === optionId ? { ...option, currentValue: value } : option)),
    }));
    try {
      const { options } = await client().request("threads.setOption", { threadId, optionId, value });
      patchOpen(threadId, () => ({ options }));
      return options.some((option) => option.id === optionId && option.currentValue === value);
    } catch (error) {
      toast.error(errorMessage(error));
      void actions.openThread(threadId, true);
      return false;
    }
  },

  async updateThread(threadId: string, patch: { title?: string; archived?: boolean; pinned?: boolean }): Promise<boolean> {
    try {
      const { thread } = await client().request("threads.update", { threadId, ...patch });
      mergeSummaries([thread]);
      return true;
    } catch (error) {
      toast.error(errorMessage(error));
      return false;
    }
  },

  async acknowledgeFailure(threadId: string, failureId: string) {
    try {
      const { thread } = await client().request("threads.acknowledgeFailure", { threadId, failureId });
      const current = get().threads[threadId] ?? get().open[threadId]?.summary;
      if (current?.unseenFailureId === failureId) mergeSummaries([thread]);
    } catch (error) {
      toast.error(errorMessage(error));
    }
  },

  refreshGitStatus(cwd: string): Promise<GitStatusResult | null> {
    const inflight = gitInflight.get(cwd);
    if (inflight) return inflight;
    const promise = client()
      .request("workspace.gitStatus", { cwd })
      .then((status) => {
        set({ gitStatus: { ...get().gitStatus, [cwd]: status } });
        return status;
      })
      .catch(() => null)
      .finally(() => gitInflight.delete(cwd));
    gitInflight.set(cwd, promise);
    return promise;
  },

  refreshWorktrees(cwd: string): Promise<WorktreesResult | null> {
    const inflight = worktreeInflight.get(cwd);
    if (inflight) return inflight;
    const promise = client()
      .request("workspace.worktrees", { cwd })
      .then((result) => {
        set({ worktrees: { ...get().worktrees, [cwd]: result } });
        return result;
      })
      .catch(() => null)
      .finally(() => worktreeInflight.delete(cwd));
    worktreeInflight.set(cwd, promise);
    return promise;
  },

  async rollbackThread(threadId: string, beforeTurnId: string, lastSeenUserMessageId: string, content: ContentBlock[], allowBackgroundRelease: boolean) {
    const previous = get().drafts[threadId] ?? emptyDraft;
    const previousAttempt = sendAttempts.get(threadId);
    const wasUnconfirmed = get().unconfirmedDrafts[threadId];
    const restoredImages = actions.restoreDraft(threadId, content);
    const preserved = get().drafts[threadId];
    try {
      const result = await client().request("threads.rollback", {
        threadId, beforeTurnId, lastSeenUserMessageId,
        ...(allowBackgroundRelease ? { allowBackgroundRelease } : {}),
      });
      applySnapshot(threadId, result);
      const cwd = result.thread.cwd;
      if (cwd) void actions.refreshGitStatus(cwd);
      return { keepDraft: true, restoredImages };
    } catch (error) {
      const background = error instanceof RpcFailure && error.code === "background_work";
      if (!background) toast.error(errorMessage(error));
      const rejected = error instanceof RpcFailure && [
        "bad_request", "busy", "background_work", "not_found", "not_resumable", "auth_required", "unauthorized",
      ].includes(error.code);
      if (rejected && get().drafts[threadId] === preserved) {
        actions.updateDraft(threadId, () => previous);
        if (previousAttempt) {
          sendAttempts.set(threadId, previousAttempt);
          persistDrafts(threadId);
        }
        if (wasUnconfirmed) set({ unconfirmedDrafts: { ...get().unconfirmedDrafts, [threadId]: true } });
      }
      return { keepDraft: !rejected, restoredImages, background };
    }
  },

  openSideDrawer() {
    set({ rightDrawer: { kind: "side" } });
  },

  setSideDraft(threadId: string, text: string) {
    const { [threadId]: _, ...rest } = get().sideDrafts;
    set({ sideDrafts: text ? { ...rest, [threadId]: text } : rest });
  },

  /** Adds a quote to the end of the side question box and opens the side panel. */
  quoteAside(threadId: string, quote: string) {
    const current = get().sideDrafts[threadId] ?? "";
    const { text } = insertBlock(current, current.length, current.length, quote);
    set({ sideDrafts: { ...get().sideDrafts, [threadId]: text }, rightDrawer: { kind: "side" } });
  },

  clearSide(threadId: string) {
    const { [threadId]: _, ...sideQuestions } = get().sideQuestions;
    set({ sideQuestions });
  },

  askSide(threadId: string, question: string) {
    const earlier = get().sideQuestions[threadId] ?? [];
    const id = ++sideQuestionSeq;
    set({ sideQuestions: { ...get().sideQuestions, [threadId]: [...earlier, { id, question, answer: null, error: null }] } });
    const settle = (patch: Partial<SideQuestion>) => {
      const entries = get().sideQuestions[threadId];
      if (!entries) return;
      const settled = entries.map((entry) => (entry.id === id ? { ...entry, ...patch } : entry));
      set({ sideQuestions: { ...get().sideQuestions, [threadId]: settled } });
    };
    client()
      .request("threads.sideQuestion", { threadId, question })
      .then(({ answer }) => settle({ answer }))
      .catch((error: unknown) => settle({ error: errorMessage(error) }));
  },

  async rewindFiles(threadId: string, userMessageId: string, dryRun: boolean): Promise<RewindFilesResult> {
    const result = await client().request("threads.rewindFiles", { threadId, userMessageId, dryRun });
    if (!dryRun && result.canRewind) {
      const cwd = threadCwd(threadId);
      if (cwd) void actions.refreshGitStatus(cwd);
    }
    return result;
  },

  openPreviewDrawer(cwd: string, path: string, line?: number) {
    set({ rightDrawer: { kind: "preview", cwd, path, ...(line ? { line } : {}) } });
  },

  async openExternal(cwd: string, target: OpenTarget, path?: string, line?: number) {
    await client()
      .request("workspace.openExternal", { cwd, target, ...(path ? { path } : {}), ...(line ? { line } : {}) })
      .catch((error) => toast.error(errorMessage(error)));
  },

  async detach(threadId: string, force = false): Promise<boolean> {
    try {
      await client().request("threads.detach", force ? { threadId, force } : { threadId });
      return true;
    } catch (error) {
      if (!force && error instanceof RpcFailure && error.code === "background_work") {
        useStore.setState({ detachPrompt: { threadId, message: error.message } });
      } else {
        toast.error(errorMessage(error));
      }
      return false;
    }
  },

  dismissDetachPrompt() {
    useStore.setState({ detachPrompt: null });
  },

  async addProject(path: string) {
    const project = await client().request("projects.add", { path });
    if (!get().projects.some((p) => p.path === project.path)) set({ projects: [...get().projects, project] });
    return project;
  },

  /** Next page of the flat, newest-first list. */
  async loadMoreThreads() {
    const cursor = get().threadsCursor;
    if (!cursor || get().loadingMore) return;
    set({ loadingMore: true });
    try {
      const page = await client().request("threads.list", { ...rootListParams(), limit: FIRST_PAGE, cursor });
      mergeSummaries(page.threads);
      set({ threadsCursor: page.nextCursor });
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      set({ loadingMore: false });
    }
  },

  /** More threads of one project, independent of the flat list. */
  async loadProjectThreads(path: string) {
    const cursors = get().projectCursors;
    if (cursors[path] === null || get().loadingMore) return;
    set({ loadingMore: true });
    try {
      const cursor = cursors[path];
      const page = await client().request("threads.list", {
        projectPath: path,
        ...rootListParams(),
        limit: PROJECT_PAGE,
        ...(cursor ? { cursor } : {}),
      });
      mergeSummaries(page.threads);
      set({ projectCursors: { ...get().projectCursors, [path]: page.nextCursor } });
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      set({ loadingMore: false });
    }
  },

  refreshAgents() {
    return fetchAgents(true);
  },

  async archiveProjectThreads(path: string) {
    return client().request("projects.archiveThreads", { path });
  },

  async setThreadsArchived(threadIds: string[], archived: boolean) {
    try {
      for (let i = 0; i < threadIds.length; i += 8) {
        const chunk = threadIds.slice(i, i + 8);
        const results = await Promise.all(chunk.map((threadId) => client().request("threads.update", { threadId, archived })));
        mergeSummaries(results.map((r) => r.thread));
      }
    } catch (error) {
      toast.error(errorMessage(error));
    }
  },
  /** Resolves to false when the folder stays listed because sessions still point at it. */
  async removeProject(path: string) {
    await client().request("projects.remove", { path });
    const { projects } = await client().request("projects.list", {});
    set({ projects });
    return !projects.some((project) => project.path === path);
  },

  async updateProject(path: string, patch: { name?: string; pinned?: boolean; hidden?: boolean }) {
    try {
      const project = await client().request("projects.update", { path, ...patch });
      set({ projects: get().projects.map((p) => (p.path === path ? project : p)) });
    } catch (error) {
      toast.error(errorMessage(error));
    }
  },

  /** Records an explicit choice so the default expand rule no longer applies to this project. */
  toggleProject(path: string, currentlyCollapsed: boolean) {
    const projectExpanded = { ...get().projectExpanded, [path]: currentlyCollapsed };
    savePrefs({ projectExpanded });
    set({ projectExpanded });
  },

  setSettings(settings: Settings) {
    set({ settings });
  },

  /** Where quick chats live decides which threads the sidebar lists as quick chats. */
  setStorage(storage: StorageStatus) {
    storageWrites += 1;
    const quickChatDirs = [storage.quickChats.path, ...storage.earlierQuickChats.map((folder) => folder.path)];
    set((state) => ({ storage, ...(state.app ? { app: { ...state.app, quickChatDirs } } : {}) }));
  },

  /** A status read that a change overtook is dropped, so the page never steps back. A refresh
   * asked for while one is under way reads once more after it. */
  refreshStorage(): Promise<void> {
    if (storageRead) {
      storageReadAgain = true;
      return storageRead;
    }
    const writes = storageWrites;
    storageRead = client()
      .request("storage.status", {})
      .then((storage) => {
        if (storageWrites === writes) actions.setStorage(storage);
      })
      .finally(() => {
        storageRead = null;
        if (storageReadAgain) {
          storageReadAgain = false;
          void actions.refreshStorage().catch(() => undefined);
        }
      });
    return storageRead;
  },

  setFilters(patch: Partial<Filters>) {
    const previous = get().filters;
    const filters = { ...previous, ...patch };
    savePrefs({ filters }, true);
    set({ filters });
    if ((prefsLoaded || get().threadsLoaded) && (filters.showInternal !== previous.showInternal || filters.sources.join(",") !== previous.sources.join(","))) {
      void loadThreads().catch((error) => toast.error(errorMessage(error)));
    }
  },

  retargetNewDraft(from: string | null, to: string | null) {
    const source = newDraftKey(from);
    const destination = newDraftKey(to);
    const current = get().drafts;
    const draft = current[source];
    if (!draft || source === destination || sendAttempts.has(source) || current[destination]) return;
    if (draftStorageLocal) {
      const saved = restoreLocalDrafts()?.[destination];
      if (saved) {
        set({ drafts: { ...current, [destination]: saved } });
        return;
      }
    }
    const drafts = { ...current, [destination]: draft };
    delete drafts[source];
    set({ drafts });
    persistDrafts(destination, source);
  },

  updateDraft(key: string, update: (draft: Draft) => Draft) {
    const drafts = { ...get().drafts };
    const previous = drafts[key] ?? emptyDraft;
    const draft = update(previous);
    const changed = draft.text !== previous.text || draft.attachments !== previous.attachments || draft.mentioned !== previous.mentioned;
    if (changed) {
      sendAttempts.delete(key);
    }
    if (draft.text || draft.attachments.length || draft.mentioned.length) drafts[key] = draft;
    else delete drafts[key];
    if (changed && get().unconfirmedDrafts[key]) {
      const unconfirmedDrafts = { ...get().unconfirmedDrafts };
      delete unconfirmedDrafts[key];
      set({ drafts, unconfirmedDrafts });
    } else {
      set({ drafts });
    }
    persistDrafts(key);
  },

  /** Puts a sent message back in the composer, above whatever is already there. Returns false when
   * part of it has no data left to restore. */
  restoreDraft(key: string, content: ContentBlock[]): boolean {
    const text = content.flatMap((block) => (block.type === "text" ? [block.text] : [])).join("\n");
    const mentioned = content.flatMap((block) => (block.type === "file" ? [block.path] : []));
    const images = content.filter((block) => block.type === "image");
    const attachments = images.flatMap(({ mimeType, data }) =>
      data ? [{ id: nextAttachmentId(), mimeType, data, url: `data:${mimeType};base64,${data}` }] : [],
    );
    actions.updateDraft(key, (current) => ({
      text: [text, current.text].filter((part) => part.trim()).join("\n\n"),
      attachments: [...attachments, ...current.attachments],
      mentioned: [...new Set([...mentioned, ...current.mentioned])],
    }));
    return attachments.length === images.length;
  },

  dismissUnconfirmedDraft(key: string) {
    if (!get().unconfirmedDrafts[key]) return;
    const unconfirmedDrafts = { ...get().unconfirmedDrafts };
    delete unconfirmedDrafts[key];
    set({ unconfirmedDrafts });
  },

  confirmVerbatimResend(key: string) {
    sendAttempts.delete(key);
    persistDrafts(key);
    if (get().unconfirmedDrafts[key]) {
      const unconfirmedDrafts = { ...get().unconfirmedDrafts };
      delete unconfirmedDrafts[key];
      set({ unconfirmedDrafts });
    }
  },

  async refreshVoice() {
    try {
      const voice = await client().request("voice.status", {});
      set({ voice });
      return voice;
    } catch {
      return null;
    }
  },

  /** Downloads a local voice model (the active one when `modelId` is omitted). A model
   * downloaded on purpose becomes the active one. */
  async installVoice(modelId?: string): Promise<boolean> {
    set({ voiceProgress: { stage: "downloading_runtime", downloadedBytes: 0, totalBytes: 1, done: false, error: null } });
    try {
      const voice = await client().request("voice.install", modelId ? { modelId } : {});
      set({ voice, voiceProgress: null });
      if (modelId && voice.activeModelId !== modelId) await actions.useVoiceModel(modelId);
      return true;
    } catch (error) {
      set({ voiceProgress: null });
      toast.error(errorMessage(error));
      void actions.refreshVoice();
      return false;
    }
  },

  async uninstallVoice(modelId?: string) {
    try {
      const voice = await client().request("voice.uninstall", modelId ? { modelId } : {});
      set({ voice, voiceProgress: null });
    } catch (error) {
      toast.error(errorMessage(error));
    }
  },

  async useVoiceModel(modelId: string): Promise<VoiceStatus | null> {
    try {
      const settings = await client().request("settings.update", { patch: { voice: { modelId } } as never });
      set({ settings });
      return await actions.refreshVoice();
    } catch (error) {
      toast.error(errorMessage(error));
      return null;
    }
  },
};

/** Keys of the projects the user hid. Hiding covers threads whose folder is the project itself,
 * not projects in its subfolders; the core's search applies the same rule. */
export function hiddenProjectKeys(projects: readonly Pick<Project, "path" | "hidden">[]) {
  return new Set(projects.filter((project) => project.hidden).map((project) => normalizePathKey(project.path)));
}

/** Threads that live in a project the user hid stay out of lists and search unless shown. */
export function useHiddenFilter() {
  const projects = useStore((s) => s.projects);
  const showHidden = useStore((s) => s.filters.showHidden);
  const hidden = hiddenProjectKeys(projects);
  return (thread: ThreadSummary) => showHidden || !hidden.has(normalizePathKey(thread.cwd));
}

/** The desktop's own window, not a paired phone: only it may open folders, editors and terminals. */
export function useIsLocalDesktop() {
  return useStore((s) => s.app !== null && !s.app.remoteClient);
}
