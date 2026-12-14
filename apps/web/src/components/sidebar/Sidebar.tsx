import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ChevronDownIcon,
  CircleAlertIcon,
  CodeIcon,
  CopyIcon,
  CornerDownRightIcon,
  EyeIcon,
  EyeOffIcon,
  FolderIcon,
  FolderMinusIcon,
  FolderOpenIcon,
  FolderPlusIcon,
  FolderXIcon,
  ListFilterIcon,
  LoaderCircleIcon,
  MessageCircleQuestionIcon,
  MoreHorizontalIcon,
  PanelLeftCloseIcon,
  PencilIcon,
  PinIcon,
  PinOffIcon,
  ScrollTextIcon,
  SearchIcon,
  SettingsIcon,
  SquarePenIcon,
  SquareTerminalIcon,
  UnplugIcon,
  XIcon,
} from "lucide-react";
import { createContext, memo, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import type { AppInfo, Project, ThreadSummary } from "~/api/types";
import { useT } from "~/i18n";
import { normalizePathKey as normalize, relativeTime } from "~/lib/format";
import { ariaShortcut, formatShortcut, useBinding } from "~/lib/keyboard";
import { cn, copyText } from "~/lib/utils";
import { RpcFailure } from "~/api/protocol";
import { type SidebarScope, setSidebarGroupOpen, setSidebarScope, THREAD_SOURCES, usePrefs } from "~/state/prefs";
import { actions, compareActive, hasUnseenFailure, hiddenProjectKeys, isActiveRootThread, isCatalogStub, needsThreadAttention, useIsLocalDesktop, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { UsageOverviewButton } from "../chat/RateLimits";
import { FolderBrowser } from "../FolderBrowser";
import { useNow } from "../hooks";
import { ProjectMonogram } from "../ProjectMonogram";
import { RenameDialog } from "../RenameDialog";
import { Button } from "../ui/button";
import {
  ContextMenu,
  Dialog,
  DialogDescription,
  DialogPopup,
  DialogTitle,
  Menu,
  MenuCheckboxItem,
  MenuGroupLabel,
  MenuItem,
  MenuPopup,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
  Tip,
} from "../ui/overlay";
import { useHeaderChromeClass, useSidebarBrand, useWindowDragProps } from "../WindowChrome";
import { VerreMark } from "../VerreMark";

const PAGE = 5;
const QUICK_KEY = "\u0000quick";

const rowBase =
  "group/sidebar-row relative flex w-full cursor-pointer select-none items-center gap-2.5 overflow-hidden rounded-md text-left outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring";

function StatusLabel({ thread, iconOnly }: { thread: ThreadSummary; iconOnly?: boolean }) {
  const t = useT();
  const status =
    thread.status === "running"
      ? { Icon: LoaderCircleIcon, className: "text-info-foreground", spin: true }
      : thread.status === "awaiting_input"
        ? { Icon: MessageCircleQuestionIcon, className: "text-warning-foreground", spin: false }
        : hasUnseenFailure(thread)
          ? { Icon: CircleAlertIcon, className: "text-error-foreground", spin: false }
          : null;
  if (!status || thread.status === "idle") return null;
  const label = t(`status.${thread.status}`);
  return (
    <span className={cn("inline-flex items-center gap-1 text-xs font-medium", status.className)} title={iconOnly ? label : undefined}>
      <status.Icon className={cn(iconOnly ? "size-3.5" : "size-3", status.spin && "animate-spin")} aria-label={iconOnly ? label : undefined} />
      {iconOnly ? null : label}
    </span>
  );
}

const ROW_HEIGHT = { project: 40, thread: 37, more: 29, empty: 29, loadall: 37, section: 40, heading: 32, subgroup: 30 } as const;

type Heading = "active" | "pinned" | "quick" | "projects";

type SidebarRow =
  | { kind: "project"; key: string; project: Pick<Project, "path" | "name" | "exists" | "pinned" | "hidden">; suffix?: string; count: number; archivable: number; collapsed: boolean; attention: string | null }
  | { kind: "thread"; key: string; thread: ThreadSummary; inProject: boolean; context?: string; childrenOpen?: boolean; parentId?: string }
  | { kind: "more"; key: string; path: string; hidden: number; remote: number; expanded: boolean; flat?: boolean }
  | { kind: "section"; key: string; group: SectionGroup; count: number; open: boolean }
  | { kind: "subgroup"; key: string; group: string; count: number; open: boolean }
  | { kind: "heading"; key: string; heading: Heading; count: number }
  | { kind: "loadall"; key: string }
  | { kind: "empty"; key: string; text: string; inProject?: boolean; nested?: boolean };

type SectionGroup = "older" | "missing" | "archived";

const DAY = 86_400_000;

/** Throwaway checkouts and temp folders: kept out of the main list unless something is happening there. */
export function isScratchOrTempPath(path: string) {
  const p = path.replace(/^\\\\\?\\/, "").replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  const base = p.split("/").at(-1) ?? "";
  if (base.startsWith("tmp.") || base.startsWith("scratch-") || base.startsWith("temp-")) return true;
  return (
    /(^|\/)\.orchestra(\/|$)/.test(p) ||
    /(^|\/)\.(?:verre|vetro)(\/|$)/.test(p) ||
    /(^|\/)temp(\/|$)/.test(p) ||
    /^(\/private)?\/tmp(\/|$)/.test(p) ||
    /^\/var\/folders\//.test(p)
  );
}

const QUICK_CHAT_PATHS = [
  /(?:^|[\\/])Documents[\\/]Codex[\\/]\d{4}-\d{2}-\d{2}(?:[\\/]|$)/i,
  /(?:^|[\\/])\.codex[\\/]worktrees[\\/]/i,
  /(?:^|[\\/])Claude-Data[\\/].*[\\/]scratch-workspaces[\\/]/i,
  /(?:^|[\\/])\.(?:verre|vetro)[\\/]scratch(?:[\\/]|$)/i,
];

/** Folders an agent's desktop app or Verre creates for a one-off quick chat, and the home folder
 * agents fall back to when no project was chosen. */
function isQuickChatPath(path: string | null, app?: Pick<AppInfo, "quickChatDirs" | "homeDir"> | null) {
  if (!path || !path.trim()) return true;
  if (QUICK_CHAT_PATHS.some((pattern) => pattern.test(path))) return true;
  if (app && normalize(path) === normalize(app.homeDir)) return true;
  const clean = (value: string) => value.replace(/^\\\\\?\\/, "").replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  const target = clean(path);
  return (app?.quickChatDirs ?? []).some((dir) => {
    const root = clean(dir);
    return target === root || target.startsWith(`${root}/`);
  });
}

/** Threads in quick chat folders are listed flat under Quick chats instead of as one-thread
 * projects, unless the user pinned, hid or added that folder, which keeps it a project. */
export function isQuickChatFolder(
  path: string | null,
  projects: readonly Pick<Project, "path" | "pinned" | "hidden" | "added">[],
  app?: Pick<AppInfo, "quickChatDirs" | "homeDir"> | null,
) {
  if (!isQuickChatPath(path, app)) return false;
  const key = normalize(path);
  return !projects.some((project) => (project.pinned || project.hidden || project.added) && normalize(project.path) === key);
}

function basename(path: string | null) {
  return (path ?? "").split(/[\\/]/).filter(Boolean).at(-1) ?? "";
}

function byPinThenRecent(a: ThreadSummary, b: ThreadSummary) {
  return Number(b.pinned) - Number(a.pinned) || b.updatedAt - a.updatedAt;
}

const RenameContext = createContext<(thread: ThreadSummary) => void>(() => undefined);

function toggleThreadArchive(thread: ThreadSummary, t: ReturnType<typeof useT>) {
  const next = !thread.archived;
  const wasUnread = next && !!useStore.getState().unreadCompleted[thread.id];
  void actions.updateThread(thread.id, { archived: next }).then((ok) => {
    if (ok && next) {
      toast.info(t("thread.archivedToast"), {
        label: t("common.undo"),
        onClick: () =>
          void actions.updateThread(thread.id, { archived: false }).then((restored) => {
            if (restored && wasUnread) actions.restoreUnread(thread.id);
          }),
      });
    }
  });
}
function copy(text: string, t: ReturnType<typeof useT>) {
  void copyText(text).then((ok) => (ok ? toast.success(t("common.copied")) : undefined));
}

function ThreadMenuItems({ thread }: { thread: ThreadSummary }) {
  const t = useT();
  const local = useIsLocalDesktop();
  const app = useStore((s) => s.app);
  const rename = useContext(RenameContext);
  const cwd = thread.cwd?.trim() ? thread.cwd : null;
  const projects = useStore((s) => s.projects);
  const quick = isQuickChatFolder(cwd, projects, app);
  const failureId = hasUnseenFailure(thread) ? thread.unseenFailureId : null;
  return (
    <>
      {failureId ? (
        <MenuItem onClick={() => void actions.acknowledgeFailure(thread.id, failureId)}>
          <EyeIcon />
          {t("thread.acknowledgeFailure")}
        </MenuItem>
      ) : null}
      <MenuItem onClick={() => rename(thread)}>
        <PencilIcon />
        {t("thread.rename")}
      </MenuItem>
      <MenuItem onClick={() => void actions.updateThread(thread.id, { pinned: !thread.pinned })}>
        {thread.pinned ? <PinOffIcon /> : <PinIcon />}
        {thread.pinned ? t("thread.unpin") : t("thread.pin")}
      </MenuItem>
      <MenuItem onClick={() => toggleThreadArchive(thread, t)}>
        {thread.archived ? <ArchiveRestoreIcon /> : <ArchiveIcon />}
        {thread.archived ? t("thread.unarchive") : t("thread.archive")}
      </MenuItem>
      {cwd && (!quick || local) ? (
        <>
          <MenuSeparator />
          {!quick ? (
            <MenuItem onClick={() => actions.navigate({ view: "new", projectPath: cwd, agentId: thread.agentId })}>
              <SquarePenIcon />
              <span className="min-w-0 truncate">{t("sidebar.newThreadIn", { name: basename(cwd) })}</span>
            </MenuItem>
          ) : null}
          {local ? (
            <MenuItem onClick={() => void actions.openExternal(cwd, "folder")}>
              <FolderOpenIcon />
              {t("open.folder")}
            </MenuItem>
          ) : null}
        </>
      ) : null}
      <MenuSeparator />
      <MenuItem onClick={() => copy(thread.nativeId, t)}>
        <CopyIcon />
        {t("thread.copyId")}
      </MenuItem>
      {cwd ? (
        <MenuItem onClick={() => copy(cwd, t)}>
          <CopyIcon />
          {t("open.copyPath")}
        </MenuItem>
      ) : null}
      <MenuItem
        onClick={() => {
          actions.navigate({ view: "thread", threadId: thread.id });
          actions.openRawDrawer();
        }}
      >
        <ScrollTextIcon />
        {t("thread.rawLog")}
      </MenuItem>
      {thread.live ? (
        <MenuItem onClick={() => void actions.detach(thread.id).then((done) => done && toast.info(t("thread.detached")))}>
          <UnplugIcon />
          {t("thread.detach")}
        </MenuItem>
      ) : null}
    </>
  );
}

const ThreadRow = memo(function ThreadRow({
  thread,
  active,
  now,
  inProject,
  context,
  childrenOpen,
  onToggleChildren,
  parentId,
}: {
  thread: ThreadSummary;
  active: boolean;
  now: number;
  inProject: boolean;
  context?: string;
  childrenOpen?: boolean;
  onToggleChildren?: (threadId: string) => void;
  /** Set for a linked child listed under its parent: opening it shows the parent with the child in the drawer. */
  parentId?: string;
}) {
  const t = useT();
  const busy = needsThreadAttention(thread);
  const unread = useStore((s) => !!s.unreadCompleted[thread.id]);
  const toggle = (event: React.SyntheticEvent) => {
    event.preventDefault();
    event.stopPropagation();
    onToggleChildren?.(thread.id);
  };
  return (
    <ContextMenu content={() => <ThreadMenuItems thread={thread} />}>
      <button
        type="button"
        aria-current={active ? "page" : undefined}
        onClick={() => {
          if (!parentId) {
            actions.navigate({ view: "thread", threadId: thread.id });
            return;
          }
          actions.navigate({ view: "thread", threadId: parentId });
          actions.openChildDrawer(thread.id, parentId);
        }}
        title={context ? `${thread.title} · ${thread.cwd ?? context}` : undefined}
        className={cn(
          rowBase,
          "h-9 pe-2.5",
          parentId ? "ps-4" : "ps-2.5",
          inProject && (parentId ? "ps-6" : "ps-4.5"),
          active
            ? "bg-sidebar-row-active text-sidebar-foreground light:ring-1 light:ring-inset light:ring-sidebar-border/70"
            : "text-sidebar-foreground hover:bg-sidebar-row-hover data-popup-open:bg-sidebar-row-hover",
        )}
      >
        {parentId ? <CornerDownRightIcon className="size-3 shrink-0 text-sidebar-muted-foreground/60" /> : null}
        <span
          className={cn(
            "flex shrink-0 items-center transition-opacity",
            !active && !busy && !unread && "opacity-60 group-focus-within/sidebar-row:opacity-100 group-hover/sidebar-row:opacity-100",
          )}
        >
          <AgentIcon agentId={thread.agentId} className="size-4" />
        </span>
        <span
          className={cn(
            "min-w-0 flex-1 truncate text-start text-sm",
            active || busy || unread ? "font-medium text-sidebar-foreground" : "text-sidebar-foreground/80 group-hover/sidebar-row:text-sidebar-foreground",
            thread.archived && "italic",
          )}
        >
          {thread.title}
        </span>
        {context ? <span className="max-w-[35%] shrink truncate text-xs text-sidebar-muted-foreground">{context}</span> : null}
        {thread.pinned ? <PinIcon className="size-3 shrink-0 text-sidebar-muted-foreground/80" aria-label={t("thread.pinned")} /> : null}
        {thread.childCount > 0 && onToggleChildren ? (
          <span
            role="button"
            tabIndex={0}
            aria-expanded={!!childrenOpen}
            aria-label={childrenOpen ? t("sidebar.hideChildren") : t("sidebar.showChildren")}
            title={`${t("sidebar.children", { n: thread.childCount })} · ${childrenOpen ? t("sidebar.hideChildren") : t("sidebar.showChildren")}`}
            onClick={toggle}
            onKeyDown={(event) => (event.key === "Enter" || event.key === " ") && toggle(event)}
            className={cn(
              "inline-flex h-5 shrink-0 items-center gap-0.5 rounded px-1 text-[11px] tabular-nums text-sidebar-muted-foreground/80 outline-none transition-opacity hover:bg-sidebar-row-active hover:text-sidebar-foreground focus-visible:opacity-100 focus-visible:ring-1 focus-visible:ring-ring",
              childrenOpen ? "opacity-100" : "opacity-0 group-focus-within/sidebar-row:opacity-100 group-hover/sidebar-row:opacity-100 pointer-coarse:opacity-100",
            )}
          >
            <ChevronDownIcon className={cn("size-3 transition-transform", !childrenOpen && "-rotate-90")} />
            {thread.childCount}
          </span>
        ) : thread.childCount > 0 ? (
          <span
            className="inline-flex shrink-0 items-center gap-0.5 text-[11px] tabular-nums text-sidebar-muted-foreground/80"
            title={t("sidebar.children", { n: thread.childCount })}
          >
            <CornerDownRightIcon className="size-3" />
            {thread.childCount}
          </span>
        ) : null}
        <span className="ml-auto flex h-6 shrink-0 items-center justify-end gap-1.5 tabular-nums text-secondary-label text-xs">
          {busy ? (
            <StatusLabel thread={thread} iconOnly={!!context} />
          ) : (
            <>
              {!parentId ? (
                <span
                  role="button"
                  tabIndex={0}
                  aria-label={thread.archived ? t("thread.unarchive") : t("thread.archive")}
                  title={thread.archived ? t("thread.unarchive") : t("thread.archive")}
                  onClick={(event) => {
                    event.preventDefault();
                    event.stopPropagation();
                    toggleThreadArchive(thread, t);
                  }}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" || event.key === " ") {
                      event.preventDefault();
                      event.stopPropagation();
                      toggleThreadArchive(thread, t);
                    }
                  }}
                  className={cn(
                    "hidden size-5 items-center justify-center rounded text-sidebar-muted-foreground outline-none hover:text-sidebar-foreground focus-visible:ring-1 focus-visible:ring-ring group-focus-within/sidebar-row:inline-flex group-hover/sidebar-row:inline-flex",
                    active ? "hover:bg-sidebar-row-hover" : "hover:bg-sidebar-row-active",
                  )}
                >
                  {thread.archived ? <ArchiveRestoreIcon className="size-3.5" /> : <ArchiveIcon className="size-3.5" />}
                </span>
              ) : null}
              {unread ? <span className="size-1.5 rounded-full bg-info" aria-label={t("sidebar.unread")} /> : null}
              <span className={cn(!parentId && "group-focus-within/sidebar-row:hidden group-hover/sidebar-row:hidden")}>
                {relativeTime(thread.updatedAt, t, now)}
              </span>
            </>
          )}
        </span>
      </button>
    </ContextMenu>
  );
});

function ProjectMenuItems({ project, onArchive, onRemove }: { project: Pick<Project, "path" | "name" | "exists" | "pinned" | "hidden">; onArchive: () => void; onRemove: () => void }) {
  const t = useT();
  const local = useIsLocalDesktop();
  return (
    <>
      {project.exists ? (
        <MenuItem onClick={() => actions.navigate({ view: "new", projectPath: project.path, agentId: null })}>
          <SquarePenIcon />
          {t("sidebar.newThread")}
        </MenuItem>
      ) : null}
      <MenuItem onClick={() => void actions.updateProject(project.path, { pinned: !project.pinned })}>
        {project.pinned ? <PinOffIcon /> : <PinIcon />}
        {project.pinned ? t("sidebar.unpin") : t("sidebar.pin")}
      </MenuItem>
      <MenuItem onClick={() => void actions.updateProject(project.path, { hidden: !project.hidden })}>
        {project.hidden ? <EyeIcon /> : <EyeOffIcon />}
        {project.hidden ? t("sidebar.unhide") : t("sidebar.hide")}
      </MenuItem>
      <MenuItem onClick={onArchive}>
        <ArchiveIcon />
        {t("sidebar.archiveProjectThreads")}
      </MenuItem>
      {local && project.exists ? (
        <>
          <MenuSeparator />
          <MenuItem onClick={() => void actions.openExternal(project.path, "folder")}>
            <FolderOpenIcon />
            {t("open.folder")}
          </MenuItem>
          <MenuItem onClick={() => void actions.openExternal(project.path, "terminal")}>
            <SquareTerminalIcon />
            {t("open.terminal")}
          </MenuItem>
          <MenuItem onClick={() => void actions.openExternal(project.path, "editor")}>
            <CodeIcon />
            {t("open.editor")}
          </MenuItem>
        </>
      ) : null}
      <MenuSeparator />
      <MenuItem onClick={() => copy(project.path, t)}>
        <CopyIcon />
        {t("open.copyPath")}
      </MenuItem>
      <MenuItem destructive onClick={onRemove}>
        <FolderMinusIcon />
        {t("sidebar.remove")}
      </MenuItem>
    </>
  );
}

const ProjectHeader = memo(function ProjectHeader({ row }: { row: Extract<SidebarRow, { kind: "project" }> }) {
  const t = useT();
  const { project, collapsed, count, archivable, attention, suffix } = row;
  const [refusal, setRefusal] = useState<string | null>(null);
  const [archiveOpen, setArchiveOpen] = useState(false);
  const [archiving, setArchiving] = useState(false);
  const archive = async () => {
    setArchiving(true);
    try {
      const result = await actions.archiveProjectThreads(project.path);
      const archivedCount = result.archivedCount;
      const archivedThreadIds = result.archivedThreadIds ?? [];
      if (archivedCount === 0) {
        toast.info(t("sidebar.archiveProjectEmpty"));
      } else {
        toast.success(
          t("sidebar.archiveProjectDone", { count: archivedCount }),
          archivedThreadIds.length > 0
            ? {
                label: t("common.undo"),
                onClick: () => void actions.setThreadsArchived(archivedThreadIds, false),
              }
            : undefined,
        );
      }
      setArchiveOpen(false);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setArchiving(false);
    }
  };
  const real = project.path !== "";
  const remove = () =>
    actions
      .removeProject(project.path)
      .then((removed) => (removed ? toast.success(t("sidebar.removed", { name: project.name })) : setRefusal(t("sidebar.removeKept"))))
      .catch((error: unknown) => {
        if (error instanceof RpcFailure && error.code === "bad_request")
          setRefusal(/sessions still point at this folder/i.test(error.message) ? t("sidebar.removeKept") : error.message);
        else if (error instanceof RpcFailure && /unknown rpc method/i.test(error.message)) setRefusal(t("sidebar.removeUnsupported"));
        else toast.error(errorMessage(error));
      });
  return (
    <div className="group/project-folder relative pt-2">
      <ContextMenu disabled={!real} content={() => <ProjectMenuItems project={project} onArchive={() => setArchiveOpen(true)} onRemove={() => void remove()} />}>
        <button
          type="button"
          aria-expanded={!collapsed}
          onClick={() => actions.toggleProject(project.path, collapsed)}
          title={project.path || undefined}
          className="flex h-8 w-full cursor-pointer items-center gap-2.5 rounded-(--control-radius) px-(--sidebar-row-content-inset) text-left outline-none hover:bg-sidebar-row-hover focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring data-popup-open:bg-sidebar-row-hover"
        >
          {project.exists && real ? (
            <ProjectMonogram name={project.name} className={cn("size-4 shrink-0", project.hidden && "opacity-55")} />
          ) : project.exists ? (
            <FolderIcon className="size-4 shrink-0 text-sidebar-muted-foreground" />
          ) : (
            <FolderXIcon className="size-4 shrink-0 text-sidebar-muted-foreground/70" />
          )}
          <span
            className={cn(
              "min-w-0 flex-1 truncate text-sm font-medium text-sidebar-foreground/90",
              (!project.exists || project.hidden) && "text-sidebar-muted-foreground",
              real &&
                (project.exists
                  ? "group-hover/project-folder:pe-13 group-focus-within/project-folder:pe-13 group-has-[[data-popup-open]]/project-folder:pe-13"
                  : "group-hover/project-folder:pe-7 group-focus-within/project-folder:pe-7 group-has-[[data-popup-open]]/project-folder:pe-7"),
              real && !attention && "pointer-coarse:pe-8",
            )}
          >
            {project.name}
            {suffix ? <span className="ms-1.5 font-normal text-xs text-sidebar-muted-foreground">{suffix}</span> : null}
          </span>
          {project.pinned ? (
            <PinIcon
              className={cn(
                "size-3 shrink-0 text-sidebar-muted-foreground/70",
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:hidden",
              )}
            />
          ) : null}
          {attention ? (
            <span
              className={cn(
                "size-1.5 shrink-0 rounded-full",
                attention,
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:me-8",
              )}
            />
          ) : null}
          {collapsed && count > 0 ? (
            <span
              className={cn(
                "shrink-0 text-xs tabular-nums text-sidebar-muted-foreground",
                real && "group-hover/project-folder:hidden group-focus-within/project-folder:hidden group-has-[[data-popup-open]]/project-folder:hidden pointer-coarse:hidden",
              )}
            >
              {count}
            </span>
          ) : null}
          <ChevronDownIcon className={cn("size-3 shrink-0 text-sidebar-muted-foreground transition-transform", collapsed && "-rotate-90")} />
        </button>
      </ContextMenu>
      {real ? (
        <span className="absolute top-2 right-6 flex h-8 items-center gap-0.5 opacity-0 focus-within:opacity-100 group-hover/project-folder:opacity-100 group-has-[[data-popup-open]]/project-folder:opacity-100 pointer-coarse:opacity-100">
          <Menu>
            <MenuTrigger
              render={
                <Button
                  size="icon-xs"
                  variant="ghost-muted"
                  aria-label={t("thread.more")}
                  className="pointer-coarse:after:min-h-8 pointer-coarse:after:min-w-8"
                />
              }
            >
              <MoreHorizontalIcon />
            </MenuTrigger>
            <MenuPopup align="end">
              <ProjectMenuItems project={project} onArchive={() => setArchiveOpen(true)} onRemove={() => void remove()} />
            </MenuPopup>
          </Menu>
          {project.exists ? (
            <Tip label={t("sidebar.newThreadIn", { name: project.name })}>
              <Button
                size="icon-xs"
                variant="ghost-muted"
                aria-label={t("sidebar.newThreadIn", { name: project.name })}
                className="pointer-coarse:hidden"
                onClick={() => actions.navigate({ view: "new", projectPath: project.path, agentId: null })}
              >
                <SquarePenIcon />
              </Button>
            </Tip>
          ) : null}
        </span>
      ) : null}
      <Dialog open={archiveOpen} onOpenChange={(open) => !archiving && setArchiveOpen(open)}>
        <DialogPopup className="max-w-md">
          <div className="flex flex-col gap-4 p-5">
            <div className="flex flex-col gap-1 pe-8">
              <DialogTitle>{t("sidebar.archiveProjectTitle", { name: project.name })}</DialogTitle>
              <DialogDescription>
                {archivable > 0
                  ? `${t("sidebar.archiveProjectCount", { count: archivable })} ${t("sidebar.archiveProjectDescription")}`
                  : t("sidebar.archiveProjectDescription")}
              </DialogDescription>
            </div>
            <div className="flex justify-end gap-2">
              <Button variant="ghost" disabled={archiving} onClick={() => setArchiveOpen(false)}>
                {t("common.cancel")}
              </Button>
              <Button disabled={archiving} onClick={() => void archive()}>
                <ArchiveIcon />
                {t("thread.archive")}
              </Button>
            </div>
          </div>
        </DialogPopup>
      </Dialog>
      <Dialog open={refusal !== null} onOpenChange={(open) => !open && setRefusal(null)}>
        <DialogPopup className="max-w-md">
          <div className="flex flex-col gap-4 p-5">
            <div className="flex flex-col gap-1 pe-8">
              <DialogTitle>{t("sidebar.removeRefusedTitle", { name: project.name })}</DialogTitle>
              <DialogDescription>{refusal}</DialogDescription>
            </div>
            <div className="flex justify-end gap-2">
              <Button variant="ghost" onClick={() => setRefusal(null)}>
                {t("common.cancel")}
              </Button>
              <Button
                onClick={() => {
                  setRefusal(null);
                  void actions.updateProject(project.path, { hidden: true });
                }}
              >
                <EyeOffIcon />
                {t("sidebar.hide")}
              </Button>
            </div>
          </div>
        </DialogPopup>
      </Dialog>
    </div>
  );
});

function HeadingRow({ row }: { row: Extract<SidebarRow, { kind: "heading" }> }) {
  const t = useT();
  const label =
    row.heading === "active"
      ? t("sidebar.active")
      : row.heading === "pinned"
        ? t("thread.pinned")
        : row.heading === "quick"
          ? t("sidebar.quickChats")
          : t("sidebar.projects");
  return (
    <div className="flex h-full items-end gap-2 px-(--sidebar-row-content-inset) pb-1 text-xs font-medium text-sidebar-muted-foreground">
      <span className="min-w-0 flex-1 truncate">{label}</span>
      {row.heading !== "projects" && row.heading !== "quick" && row.count > 0 ? <span className="tabular-nums text-sidebar-muted-foreground/70">{row.count}</span> : null}
      {row.heading === "quick" ? (
        <span className="-me-1.5 -mb-0.5 flex items-center gap-1">
          {row.count > 0 ? <span className="tabular-nums text-sidebar-muted-foreground/70">{row.count}</span> : null}
          <Tip label={t("sidebar.newThreadIn", { name: t("sidebar.quickChats") })}>
            <Button
              size="icon-xs"
              variant="ghost-muted"
              aria-label={t("sidebar.newThreadIn", { name: t("sidebar.quickChats") })}
              onClick={() => actions.navigate({ view: "new", projectPath: null, agentId: null })}
            >
              <SquarePenIcon />
            </Button>
          </Tip>
        </span>
      ) : null}
      {row.heading === "projects" ? (
        <span className="-me-1.5 -mb-0.5 flex items-center gap-0.5">
          <FilterMenu />
          <AddProjectButton />
        </span>
      ) : null}
    </div>
  );
}

function AddProjectButton() {
  const t = useT();
  const local = useIsLocalDesktop();
  const [open, setOpen] = useState(false);
  if (!local) return null;
  return (
    <>
      <Tip label={t("sidebar.addProject")}>
        <Button size="icon-xs" variant="ghost-muted" aria-label={t("sidebar.addProject")} onClick={() => setOpen(true)}>
          <FolderPlusIcon />
        </Button>
      </Tip>
      <FolderBrowser
        open={open}
        onOpenChange={setOpen}
        onChoose={(path) => {
          setOpen(false);
          actions
            .addProject(path)
            .then((project) => {
              actions.toggleProject(project.path, true);
              actions.navigate({ view: "new", projectPath: project.path, agentId: null });
            })
            .catch((error: unknown) => toast.error(errorMessage(error)));
        }}
      />
    </>
  );
}

function SubgroupRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "subgroup" }>; onToggle: (group: string, open: boolean) => void }) {
  const t = useT();
  return (
    <button
      type="button"
      aria-expanded={row.open}
      onClick={() => onToggle(row.group, !row.open)}
      className="flex h-7 w-full cursor-pointer items-center gap-1.5 rounded-md ps-5 text-left text-xs text-sidebar-muted-foreground outline-none hover:bg-sidebar-row-hover hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
    >
      <ChevronDownIcon className={cn("size-3 shrink-0 transition-transform", !row.open && "-rotate-90")} />
      <span className="min-w-0 flex-1 truncate">{t("sidebar.automated", { n: row.count })}</span>
    </button>
  );
}

/** The sidebar can hold hundreds of projects and threads; only the rows near the viewport are
 * rendered. Every row kind has a fixed height, so offsets are exact. */
function VirtualRows({
  rows,
  activeId,
  now,
  onToggleMore,
  onToggleSection,
  onToggleGroup,
  onToggleChildren,
}: {
  rows: SidebarRow[];
  activeId: string | null;
  now: number;
  onToggleMore: (path: string) => void;
  onToggleSection: (group: SectionGroup, open: boolean) => void;
  onToggleGroup: (group: string, open: boolean) => void;
  onToggleChildren: (threadId: string) => void;
}) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const [view, setView] = useState({ top: 0, height: 800 });
  const offsets = useMemo(() => {
    const list = [0];
    for (const row of rows) list.push(list.at(-1)! + rowHeight(row));
    return list;
  }, [rows]);

  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const update = () => setView({ top: scroller.scrollTop, height: scroller.clientHeight });
    const observer = new ResizeObserver(update);
    observer.observe(scroller);
    update();
    return () => observer.disconnect();
  }, []);

  const overscan = 600;
  const start = Math.max(0, upperBound(offsets, view.top - overscan) - 1);
  const end = Math.min(rows.length, upperBound(offsets, view.top + view.height + overscan));
  return (
    <div
      ref={scrollerRef}
      onScroll={(event) => setView({ top: event.currentTarget.scrollTop, height: event.currentTarget.clientHeight })}
      className="min-h-0 flex-1 overflow-y-auto px-2 pb-2 [scrollbar-gutter:stable]"
    >
      <div style={{ height: offsets.at(-1), position: "relative" }}>
        <div style={{ transform: `translateY(${offsets[start]}px)` }}>
          {rows.slice(start, end).map((row) => (
            <div key={row.key} style={{ height: rowHeight(row) }} className={row.kind === "thread" ? "pb-px" : undefined}>
              {row.kind === "project" ? (
                <ProjectHeader row={row} />
              ) : row.kind === "thread" ? (
                <ThreadRow
                  thread={row.thread}
                  active={row.thread.id === activeId}
                  now={now}
                  inProject={row.inProject}
                  context={row.context}
                  childrenOpen={row.childrenOpen}
                  onToggleChildren={row.parentId ? undefined : onToggleChildren}
                  parentId={row.parentId}
                />
              ) : row.kind === "more" ? (
                <MoreRow row={row} onToggle={onToggleMore} />
              ) : row.kind === "section" ? (
                <SectionRow row={row} onToggle={onToggleSection} />
              ) : row.kind === "subgroup" ? (
                <SubgroupRow row={row} onToggle={onToggleGroup} />
              ) : row.kind === "heading" ? (
                <HeadingRow row={row} />
              ) : row.kind === "loadall" ? (
                <LoadAllRow />
              ) : (
                <div className={cn(
                  "flex h-full items-center text-xs text-sidebar-muted-foreground",
                  row.nested ? "ps-10" : "ps-9",
                  row.inProject && (row.nested ? "ps-12" : "ps-11"),
                )}>{row.text}</div>
              )}
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

function LoadAllRow() {
  const t = useT();
  const loading = useStore((s) => s.loadingMore);
  return (
    <button
      type="button"
      disabled={loading}
      onClick={() => void actions.loadMoreThreads()}
      className="mt-2 h-8 w-full rounded-md px-(--sidebar-row-content-inset) text-left text-xs text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground disabled:opacity-60"
    >
      {loading ? t("common.loading") : t("sidebar.loadOlder")}
    </button>
  );
}

function MoreRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "more" }>; onToggle: (path: string) => void }) {
  const t = useT();
  return (
    <button
      type="button"
      onClick={() => {
        if (!row.expanded && row.hidden > 0) onToggle(row.path);
        else if (row.remote > 0) {
          if (!row.expanded) onToggle(row.path);
          void actions.loadProjectThreads(row.path);
        } else onToggle(row.path);
      }}
      className={cn(
        "h-7 w-full rounded-md text-left text-xs text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground",
        row.flat ? "ps-3" : "ps-11",
      )}
    >
      {!row.expanded && row.hidden > 0
        ? t("sidebar.showMore", { n: row.hidden + row.remote })
        : row.remote > 0
          ? t("sidebar.loadMore", { n: row.remote })
          : t("sidebar.showLess")}
    </button>
  );
}

function SectionRow({ row, onToggle }: { row: Extract<SidebarRow, { kind: "section" }>; onToggle: (group: SectionGroup, open: boolean) => void }) {
  const t = useT();
  const title =
    row.group === "older"
      ? t("sidebar.olderProjects", { n: row.count })
      : row.group === "archived"
        ? `${t("sidebar.archived")} (${row.count})`
        : t("sidebar.missingFolders", { n: row.count });
  return (
    <div className="pt-2">
      <button
        type="button"
        aria-expanded={row.open}
        onClick={() => onToggle(row.group, !row.open)}
        className="flex h-8 w-full cursor-pointer items-center gap-2 rounded-(--control-radius) px-(--sidebar-row-content-inset) text-left text-xs font-medium text-sidebar-muted-foreground outline-none hover:bg-sidebar-row-hover hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
      >
        <ChevronDownIcon className={cn("size-3 shrink-0 transition-transform", !row.open && "-rotate-90")} />
        <span className="min-w-0 flex-1 truncate">{title}</span>
      </button>
    </div>
  );
}

function rowHeight(row: SidebarRow) {
  return ROW_HEIGHT[row.kind];
}

function upperBound(offsets: number[], value: number) {
  let low = 0;
  let high = offsets.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (offsets[middle]! <= value) low = middle + 1;
    else high = middle;
  }
  return low;
}

function FilterMenu() {
  const t = useT();
  const filters = useStore((s) => s.filters);
  const agents = useStore((s) => s.agents);
  const settings = useStore((s) => s.settings);
  const threads = useStore((s) => s.threads);
  const scope = usePrefs((s) => s.sidebarScope);
  const hiddenCount = useStore((s) => s.projects.filter((p) => p.hidden).length);
  const threadAgents = useMemo(() => new Set(Object.values(threads).map((thread) => thread.agentId)), [threads]);
  const visibleAgents = useMemo(
    () =>
      agents.filter(
        (agent) =>
          filters.agentIds.includes(agent.id) ||
          threadAgents.has(agent.id) ||
          (settings?.agents[agent.id]?.enabled !== false && agent.installed),
      ),
    [agents, settings, filters.agentIds, threadAgents],
  );
  const active =
    (scope === "verre" ? 1 : 0) +
    filters.agentIds.length +
    filters.sources.length +
    (filters.showArchived ? 1 : 0) +
    (filters.showHidden ? 1 : 0) +
    (filters.showInternal ? 1 : 0);
  const toggle = <T extends string>(list: T[], value: T) => (list.includes(value) ? list.filter((v) => v !== value) : [...list, value]);
  return (
    <Menu>
      <Tip label={t("sidebar.filter")}>
        <MenuTrigger
          render={
            <Button
              size="icon-xs"
              variant="ghost-muted"
              aria-label={t("sidebar.filter")}
              className={cn(active > 0 && "text-primary [--control-icon-color:var(--primary)]")}
            />
          }
        >
          <ListFilterIcon />
        </MenuTrigger>
      </Tip>
      <MenuPopup align="end" className="w-56">
        <MenuGroupLabel>{t("sidebar.filterScope")}</MenuGroupLabel>
        <MenuRadioGroup value={scope} onValueChange={(value) => setSidebarScope(value as SidebarScope)}>
          <MenuRadioItem value="all" closeOnClick={false}>
            {t("sidebar.scopeAllFull")}
          </MenuRadioItem>
          <MenuRadioItem value="verre" closeOnClick={false}>
            {t("sidebar.scopeVerreFull")}
          </MenuRadioItem>
        </MenuRadioGroup>
        {visibleAgents.length > 0 ? (
          <>
            <MenuSeparator />
            <MenuGroupLabel>{t("sidebar.filterAgents")}</MenuGroupLabel>
            {visibleAgents.map((agent) => (
              <MenuCheckboxItem
                key={agent.id}
                checked={filters.agentIds.includes(agent.id)}
                onCheckedChange={() => actions.setFilters({ agentIds: toggle(filters.agentIds, agent.id) })}
                closeOnClick={false}
              >
                <AgentIcon agentId={agent.id} className="size-3.5" />
                {agent.name}
              </MenuCheckboxItem>
            ))}
          </>
        ) : null}
        <MenuSeparator />
        <MenuCheckboxItem
          checked={filters.showInternal}
          onCheckedChange={(checked) => actions.setFilters({ showInternal: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showInternal")}
        </MenuCheckboxItem>
        <MenuCheckboxItem
          checked={filters.showArchived}
          onCheckedChange={(checked) => actions.setFilters({ showArchived: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showArchived")}
        </MenuCheckboxItem>
        <MenuCheckboxItem
          checked={filters.showHidden}
          onCheckedChange={(checked) => actions.setFilters({ showHidden: checked })}
          closeOnClick={false}
        >
          {t("sidebar.showHidden")}
          {hiddenCount > 0 ? <span className="ms-auto text-xs tabular-nums text-muted-foreground">{hiddenCount}</span> : null}
        </MenuCheckboxItem>
        <MenuSeparator />
        <MenuGroupLabel>{t("sidebar.filterSources")}</MenuGroupLabel>
        <div className="grid grid-cols-2">
          {THREAD_SOURCES.map((source) => (
            <MenuCheckboxItem
              key={source}
              checked={filters.sources.includes(source)}
              onCheckedChange={() => actions.setFilters({ sources: toggle(filters.sources, source) })}
              closeOnClick={false}
            >
              {t(`source.${source}`)}
            </MenuCheckboxItem>
          ))}
        </div>
        {active > 0 ? (
          <MenuItem
            onClick={() => {
              setSidebarScope("all");
              actions.setFilters({ agentIds: [], sources: [], showArchived: false, showHidden: false, showInternal: false });
            }}
          >
            {t("sidebar.clearFilters")}
          </MenuItem>
        ) : null}
      </MenuPopup>
    </Menu>
  );
}

export function SidebarContent() {
  const t = useT();
  const sidebarKey = useBinding("sidebar");
  const paletteKey = useBinding("palette");
  const now = useNow(30_000);
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("sidebar");
  const brand = useSidebarBrand();
  const projects = useStore((s) => s.projects);
  const threads = useStore((s) => s.threads);
  const unreadCompleted = useStore((s) => s.unreadCompleted);
  const worktrees = useStore((s) => s.worktrees);
  const filters = useStore((s) => s.filters);
  const settings = useStore((s) => s.settings);
  const app = useStore((s) => s.app);
  const route = useStore((s) => s.route);
  const connection = useStore((s) => s.connection);
  const activeId = route.view === "thread" ? route.threadId : null;
  const openSummary = useStore((s) => (activeId ? s.open[activeId]?.summary : undefined));
  const activityDays = usePrefs((s) => s.sidebarActivityDays);
  const hideDisabled = usePrefs((s) => s.hideDisabledAgentHistory);
  const scope = usePrefs((s) => s.sidebarScope);
  const minute = Math.floor(now / 60_000);
  const [renaming, setRenaming] = useState<ThreadSummary | null>(null);

  const filtering = filters.agentIds.length > 0 || filters.sources.length > 0;
  const scoped = scope === "verre";
  const sidebarOrder = usePrefs((s) => s.sidebarOrder);

  useEffect(() => {
    const candidates = projects
      .filter((project) => project.exists && !project.hidden && !isQuickChatFolder(project.path, projects, app))
      .slice(0, 24);
    for (const project of candidates) {
      if (!useStore.getState().worktrees[project.path]) {
        void actions.refreshWorktrees(project.path);
      }
    }
  }, [projects, app]);

  const groups = useMemo(() => {
    const all = Object.values(threads)
      .filter((thread) => !thread.parent)
      .sort((a, b) => b.updatedAt - a.updatedAt);
    const disabled = (agentId: string) =>
      hideDisabled && settings?.agents[agentId]?.enabled === false && !filters.agentIds.includes(agentId);
    const baseMatches = (thread: ThreadSummary) =>
      (scope === "all" || thread.source === "verre") &&
      (filters.agentIds.length === 0 || filters.agentIds.includes(thread.agentId)) &&
      (filters.sources.length === 0 || filters.sources.includes(thread.source)) &&
      (!thread.internal || filters.showInternal || filters.sources.includes("exec")) &&
      (!isCatalogStub(thread) || filters.showInternal) &&
      !disabled(thread.agentId);
    const matches = (thread: ThreadSummary) => baseMatches(thread) && (filters.showArchived || !thread.archived);

    const knownByKey = new Map(projects.map((project) => [normalize(project.path), project]));
    const worktreeParent = new Map<string, { mainKey: string; label: string }>();
    for (const [cwdPath, info] of Object.entries(worktrees)) {
      if (!info?.isRepo || !info.mainRoot) continue;
      const mainKey = normalize(info.mainRoot);
      const mainProj = knownByKey.get(mainKey);
      if (!mainProj) continue;
      for (const wt of info.worktrees) {
        const wtKey = normalize(wt.path);
        if (wtKey === mainKey) continue;
        const proj = knownByKey.get(wtKey);
        if (proj?.pinned || Boolean(proj?.hidden) !== Boolean(mainProj.hidden)) continue;
        worktreeParent.set(wtKey, { mainKey, label: wt.branch ?? basename(wt.path) });
      }
      const selfKey = normalize(cwdPath);
      const selfProj = knownByKey.get(selfKey);
      if (selfKey !== mainKey && !worktreeParent.has(selfKey) && !selfProj?.pinned && Boolean(selfProj?.hidden) === Boolean(mainProj.hidden)) {
        const matched = info.worktrees.find((wt) => normalize(wt.path) === selfKey);
        worktreeParent.set(selfKey, { mainKey, label: matched?.branch ?? basename(cwdPath) });
      }
    }

    const loaded = new Map<string, number>();
    for (const thread of all) {
      const rawKey = normalize(thread.cwd);
      loaded.set(rawKey, (loaded.get(rawKey) ?? 0) + 1);
    }
    const byProject = new Map<string, ThreadSummary[]>();
    for (const thread of all) {
      if (!matches(thread)) continue;
      const rawKey = normalize(thread.cwd);
      const key = worktreeParent.get(rawKey)?.mainKey ?? rawKey;
      const list = byProject.get(key);
      if (list) list.push(thread);
      else byProject.set(key, [thread]);
    }
    for (const list of byProject.values()) list.sort(byPinThenRecent);
    const hiddenPaths = hiddenProjectKeys(projects);
    const quickKey = (key: string) => isQuickChatFolder(key, projects, app);
    const visiblePath = (key: string) => filters.showHidden || !hiddenPaths.has(key);

    const attention = all.filter((thread) => isActiveRootThread(thread, filters, unreadCompleted)).sort(compareActive);
    const attentionIds = new Set(attention.map((thread) => thread.id));
    const pinnedThreads = all.filter(
      (thread) =>
        thread.pinned &&
        !thread.archived &&
        !attentionIds.has(thread.id) &&
        matches(thread) &&
        visiblePath(worktreeParent.get(normalize(thread.cwd))?.mainKey ?? normalize(thread.cwd)),
    );
    const archivedShelf = filters.showArchived
      ? []
      : all.filter(
          (thread) =>
            thread.archived &&
            baseMatches(thread) &&
            visiblePath(worktreeParent.get(normalize(thread.cwd))?.mainKey ?? normalize(thread.cwd)),
        );

    const quick = [...byProject.entries()]
      .filter(([key]) => quickKey(key) && visiblePath(key))
      .flatMap(([, list]) => list)
      .sort(byPinThenRecent);

    const shown = projects.filter(
      (project) =>
        (filters.showHidden || !project.hidden) &&
        !worktreeParent.has(normalize(project.path)) &&
        !quickKey(normalize(project.path)) &&
        (scope === "all" || project.pinned || project.threadCount === 0 || byProject.has(normalize(project.path))),
    );
    const known = new Set(projects.map((project) => normalize(project.path)));
    const other = [...byProject.entries()]
      .filter(([key]) => !known.has(key) && !worktreeParent.has(key) && !quickKey(key))
      .flatMap(([, list]) => list)
      .sort(byPinThenRecent);

    const nameCounts = new Map<string, number>();
    for (const project of shown) nameCounts.set(project.name.toLowerCase(), (nameCounts.get(project.name.toLowerCase()) ?? 0) + 1);
    const suffixes = new Map<string, string>();
    for (const project of shown) {
      if ((nameCounts.get(project.name.toLowerCase()) ?? 0) < 2) continue;
      const parts = project.path.split(/[\\/]/).filter(Boolean);
      suffixes.set(project.path, parts.at(-2) ?? "");
    }

    const activeThread = activeId ? (threads[activeId] ?? openSummary) : undefined;
    const rawActiveKey = activeThread ? normalize(activeThread.cwd) : null;
    const activeKey = rawActiveKey ? (worktreeParent.get(rawActiveKey)?.mainKey ?? rawActiveKey) : null;
    const cutoff = activityDays === 0 ? null : minute * 60_000 - activityDays * DAY;
    const workspaces: ProjectEntry[] = [];
    const older: ProjectEntry[] = [];
    const missing: ProjectEntry[] = [];
    for (const project of shown) {
      const key = normalize(project.path);
      const list = byProject.get(key) ?? [];
      const newest = list.reduce<number | null>((max, thread) => Math.max(max ?? 0, thread.updatedAt), null);
      const latest = newest ?? (project.threadCount === 0 ? project.lastActivityAt : project.lastRootActivityAt);
      const busy = list.some((thread) => needsThreadAttention(thread) || !!unreadCompleted[thread.id]);
      const containsActive = key === activeKey || list.some((thread) => thread.id === activeId);
      // Folders the user added (no sessions of their own yet) or pinned stay listed even when empty.
      const manual = project.pinned || (project.threadCount === 0 && !scoped);
      const entry = { project, key, list, latest: latest ?? 0, containsActive, manual, sticky: project.pinned || busy || containsActive };
      if (entry.sticky) workspaces.push(entry);
      else if (!project.exists || isScratchOrTempPath(project.path)) {
        if (list.length > 0) missing.push(entry);
      } else if ((list.length > 0 || manual) && (cutoff === null || latest === null || latest >= cutoff)) workspaces.push(entry);
      else older.push(entry);
    }
    workspaces.sort((a, b) => Number(b.project.pinned) - Number(a.project.pinned) || b.latest - a.latest);
    older.sort((a, b) => b.latest - a.latest);
    missing.sort((a, b) => b.latest - a.latest);
    return { workspaces, older, missing, other, quick, attention, pinnedThreads, archivedShelf, worktreeParent, suffixes, loaded };
  }, [threads, projects, worktrees, unreadCompleted, filters, settings, app, hideDisabled, activityDays, minute, activeId, openSummary, scope, scoped]);

  const projectExpanded = useStore((s) => s.projectExpanded);
  const projectCursors = useStore((s) => s.projectCursors);
  const threadsCursor = useStore((s) => s.threadsCursor);
  const groupsOpen = usePrefs((s) => s.sidebarGroupsOpen);
  const [expandedMore, setExpandedMore] = useState<Record<string, boolean>>({});
  const [childrenOpen, setChildrenOpen] = useState<Record<string, boolean>>({});
  const [childrenLoading, setChildrenLoading] = useState<Record<string, boolean>>({});
  const toggleMore = useCallback((path: string) => setExpandedMore((current) => ({ ...current, [path]: !current[path] })), []);
  const toggleSection = useCallback((group: SectionGroup, open: boolean) => setSidebarGroupOpen(group, open), []);
  const toggleGroup = useCallback((group: string, open: boolean) => setSidebarGroupOpen(group, open), []);
  const toggleChildren = useCallback((threadId: string) => {
    const open = !childrenOpen[threadId];
    setChildrenOpen((current) => ({ ...current, [threadId]: open }));
    if (!open) return;
    setChildrenLoading((current) => ({ ...current, [threadId]: true }));
    void actions
      .fetchChildren(threadId)
      .catch((error: unknown) => toast.error(errorMessage(error)))
      .finally(() => setChildrenLoading((current) => ({ ...current, [threadId]: false })));
  }, [childrenOpen]);

  const childrenOf = useMemo(() => {
    const map = new Map<string, ThreadSummary[]>();
    const wanted = new Set(Object.keys(childrenOpen).filter((id) => childrenOpen[id]));
    if (wanted.size === 0) return map;
    for (const thread of Object.values(threads)) {
      const parent = thread.parent?.threadId;
      if (!parent || !wanted.has(parent)) continue;
      const list = map.get(parent);
      if (list) list.push(thread);
      else map.set(parent, [thread]);
    }
    for (const list of map.values()) list.sort((a, b) => b.updatedAt - a.updatedAt);
    return map;
  }, [threads, childrenOpen]);

  const rows = useMemo(() => {
    const out: SidebarRow[] = [];
    const explicit = (path: string): boolean | undefined => projectExpanded[path] ?? projectExpanded[normalize(path)];
    const activeThread = activeId ? (threads[activeId] ?? openSummary) : undefined;

    const pushThread = (thread: ThreadSummary, section: "active" | "pinned" | "quick" | "project" | "archived", context?: string) => {
      const inProject = section === "project";
      const open = thread.childCount > 0 && !!childrenOpen[thread.id];
      out.push({ kind: "thread", key: `${section}:${thread.id}`, thread, inProject, context, childrenOpen: open });
      if (!open) return;
      const children = childrenOf.get(thread.id) ?? [];
      if (children.length === 0) {
        out.push({ kind: "empty", key: `ce:${section}:${thread.id}`, text: childrenLoading[thread.id] ? t("common.loading") : t("drawer.noChildren"), inProject, nested: true });
      }
      for (const child of children) out.push({ kind: "thread", key: `c:${section}:${thread.id}:${child.id}`, thread: child, inProject, parentId: thread.id });
    };

    if (groups.attention.length > 0) {
      out.push({ kind: "heading", key: "h:active", heading: "active", count: groups.attention.length });
      for (const thread of groups.attention) {
        pushThread(thread, "active", isQuickChatFolder(thread.cwd, projects, app) ? t("sidebar.quickChats") : basename(thread.cwd) || undefined);
      }
    }

    if (groups.pinnedThreads.length > 0) {
      out.push({ kind: "heading", key: "h:pinned", heading: "pinned", count: groups.pinnedThreads.length });
      for (const thread of groups.pinnedThreads) {
        pushThread(thread, "pinned", isQuickChatFolder(thread.cwd, projects, app) ? t("sidebar.quickChats") : basename(thread.cwd) || undefined);
      }
    }

    const quickSection = () => {
      const quick = groups.quick;
      if (quick.length === 0) return;
      out.push({ kind: "heading", key: "h:quick", heading: "quick", count: quick.length });
      const expanded = !!expandedMore[QUICK_KEY];
      const activeIndex = quick.findIndex((thread) => thread.id === activeId);
      const limit = expanded ? quick.length : Math.max(PAGE, activeIndex + 1);
      for (const thread of quick.slice(0, limit)) pushThread(thread, "quick");
      const hidden = quick.length - Math.min(limit, quick.length);
      if (hidden > 0 || expanded) out.push({ kind: "more", key: "m:quick", path: QUICK_KEY, hidden, remote: 0, expanded, flat: true });
    };

    const remoteFor = (entry: ProjectEntry) => {
      if (filtering || scoped || entry.key === "" || projectCursors[entry.project.path] === null) return 0;
      const total = filters.showInternal ? entry.project.threadCount : entry.project.rootThreadCount;
      return Math.max(0, total - (groups.loaded.get(entry.key) ?? 0));
    };
    // A folder discovered from history whose threads are all filtered out (archived, internal,
    // another agent) would render as an empty row; only added, pinned or active folders stay.
    const listed = (entry: ProjectEntry) =>
      filtering ? entry.list.length > 0 || entry.containsActive : entry.list.length > 0 || entry.manual || entry.sticky || remoteFor(entry) > 0;

    const add = (entry: ProjectEntry, defaultExpanded: boolean, suffix?: string) => {
      const { project, list } = entry;
      const remote = remoteFor(entry);
      const collapsed = !(explicit(project.path) ?? defaultExpanded);
      const attention = !collapsed
        ? null
        : list.some((thread) => thread.status === "awaiting_input")
          ? "bg-warning"
          : list.some(hasUnseenFailure)
            ? "bg-destructive"
            : list.some((thread) => thread.status === "running" || !!unreadCompleted[thread.id])
              ? "bg-info"
              : null;
      const archivable = list.filter(
        (thread) =>
          normalize(thread.cwd) === entry.key &&
          !thread.live &&
          (thread.status === "idle" || thread.status === "error") &&
          !thread.archived &&
          !thread.pinned &&
          !thread.internal,
      ).length;
      out.push({ kind: "project", key: `p:${project.path}`, project, suffix, count: list.length, archivable, collapsed, attention });
      if (collapsed) return;
      const automated = filters.showInternal ? list.filter((thread) => thread.internal) : [];
      const normal = automated.length > 0 ? list.filter((thread) => !thread.internal) : list;
      if (list.length === 0) {
        if (remote > 0) out.push({ kind: "more", key: `m:${project.path}`, path: project.path, hidden: 0, remote, expanded: true });
        else out.push({ kind: "empty", key: `e:${project.path}`, text: project.exists ? t("sidebar.noThreads") : t("sidebar.missing"), inProject: true });
        return;
      }
      const expanded = !!expandedMore[project.path];
      const activeIndex = normal.findIndex((thread) => thread.id === activeId || thread.id === activeThread?.parent?.threadId);
      const limit = expanded ? normal.length : Math.max(PAGE, activeIndex + 1);
      for (const thread of normal.slice(0, limit)) {
        const wtInfo = groups.worktreeParent.get(normalize(thread.cwd));
        pushThread(thread, "project", wtInfo?.label);
      }
      const hidden = normal.length - Math.min(limit, normal.length);
      if (hidden > 0 || remote > 0 || expanded) out.push({ kind: "more", key: `m:${project.path}`, path: project.path, hidden, remote, expanded });
      if (automated.length > 0) {
        const group = `auto:${project.path}`;
        const open = groupsOpen[group] ?? automated.some((thread) => thread.id === activeId);
        out.push({ kind: "subgroup", key: `g:${project.path}`, group, count: automated.length, open });
        if (open) for (const thread of automated) pushThread(thread, "project");
      }
    };

    const section = (group: SectionGroup, entries: ProjectEntry[], extra: ProjectEntry | null) => {
      const count = entries.length + (extra ? 1 : 0);
      if (count === 0) return;
      const open = groupsOpen[group] ?? false;
      out.push({ kind: "section", key: `section:${group}`, group, count, open });
      if (!open) return;
      for (const entry of entries) add(entry, false, groups.suffixes.get(entry.project.path));
      if (extra) add(extra, false);
    };

    const projectsSection = () => {
      out.push({ kind: "heading", key: "h:projects", heading: "projects", count: 0 });
      const start = out.length;
      const ruleExpanded = (entry: ProjectEntry) =>
        entry.project.pinned ||
        entry.containsActive ||
        entry.list.some((thread) => thread.status === "running" || thread.status === "awaiting_input");
      const workspaces = groups.workspaces.filter(listed);
      const fallback = workspaces.some(ruleExpanded) ? null : (workspaces[0]?.project.path ?? null);
      for (const entry of workspaces) add(entry, ruleExpanded(entry) || entry.project.path === fallback, groups.suffixes.get(entry.project.path));
      section("older", groups.older.filter(listed), null);
      const otherEntry: ProjectEntry | null =
        groups.other.length > 0
          ? {
              project: {
                path: "",
                name: t("sidebar.other"),
                exists: true,
                pinned: false,
                hidden: false,
                added: false,
                threadCount: 0,
                rootThreadCount: 0,
                lastActivityAt: null,
                lastRootActivityAt: null,
              },
              key: "",
              list: groups.other,
              latest: groups.other[0]!.updatedAt,
              containsActive: false,
              manual: false,
              sticky: false,
            }
          : null;
      section("missing", groups.missing.filter(listed), otherEntry);
      if (out.length === start) {
        out.push({ kind: "empty", key: "e:projects", text: filtering || scoped ? t("sidebar.noMatches") : t("sidebar.noProjects") });
      }
    };

    if (sidebarOrder === "quickChats") {
      quickSection();
      projectsSection();
    } else {
      projectsSection();
      quickSection();
    }
    if (groups.archivedShelf.length > 0) {
      const open = groupsOpen.archived ?? groups.archivedShelf.some((thread) => thread.id === activeId);
      out.push({ kind: "section", key: "section:archived", group: "archived", count: groups.archivedShelf.length, open });
      if (open) {
        const expanded = !!expandedMore["\u0000archived"];
        const limit = expanded ? groups.archivedShelf.length : Math.max(PAGE * 2, groups.archivedShelf.findIndex((th) => th.id === activeId) + 1);
        for (const thread of groups.archivedShelf.slice(0, limit)) {
          pushThread(thread, "archived", isQuickChatFolder(thread.cwd, projects, app) ? t("sidebar.quickChats") : basename(thread.cwd) || undefined);
        }
        const hidden = groups.archivedShelf.length - Math.min(limit, groups.archivedShelf.length);
        if (hidden > 0 || expanded) out.push({ kind: "more", key: "m:archived", path: "\u0000archived", hidden, remote: 0, expanded, flat: true });
      }
    }
    if (threadsCursor) out.push({ kind: "loadall", key: "loadall" });
    return out;
  }, [
    groups,
    unreadCompleted,
    projectExpanded,
    expandedMore,
    groupsOpen,
    childrenOpen,
    childrenLoading,
    childrenOf,
    activeId,
    threads,
    openSummary,
    filtering,
    scoped,
    filters.showInternal,
    t,
    app,
    projects,
    projectCursors,
    threadsCursor,
    sidebarOrder,
  ]);

  return (
    <RenameContext value={setRenaming}>
      <div className="flex h-full min-h-0 flex-col select-none">
        <div {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-1 ps-4 pe-2", chromeClass)}>
          {brand ? (
            <>
              <VerreMark className="size-4.5" />
              <span className="ms-1 flex-1 truncate font-medium text-sm tracking-tight">{t("app.name")}</span>
            </>
          ) : null}
          <Tip label={sidebarKey ? `${t("sidebar.collapse")} · ${formatShortcut(sidebarKey)}` : t("sidebar.collapse")}>
            <Button
              size={brand ? "icon-xs" : "icon-sm"}
              variant="ghost-muted"
              aria-label={t("sidebar.collapse")}
              className={cn("max-md:hidden", !brand && "-ms-1.5")}
              onClick={actions.toggleSidebar}
            >
              <PanelLeftCloseIcon />
            </Button>
          </Tip>
        </div>
        <div className="flex shrink-0 flex-col gap-1 px-2 pb-2">
          <div className="flex items-center gap-1 pointer-coarse:gap-1.5">
            <Tip label={paletteKey ? `${t("sidebar.search")} · ${formatShortcut(paletteKey)}` : t("sidebar.search")} side="bottom">
              <button
                type="button"
                aria-keyshortcuts={ariaShortcut(paletteKey)}
                onClick={() => useStore.setState({ paletteOpen: true })}
                className={cn(
                  rowBase,
                  "h-8 min-w-0 flex-1 gap-2 rounded-(--control-radius) px-(--sidebar-row-content-inset) text-sm text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active",
                )}
              >
                <SearchIcon className="size-4 shrink-0 text-sidebar-muted-foreground transition-colors group-hover/sidebar-row:text-sidebar-foreground" />
                <span className="min-w-0 flex-1 truncate font-medium">{t("sidebar.search")}</span>
              </button>
            </Tip>
            <Tip label={t("sidebar.newThread")} side="bottom">
              <Button
                size="icon-sm"
                variant="ghost-muted"
                aria-label={t("sidebar.newThread")}
                aria-current={route.view === "new" && !route.projectPath ? "page" : undefined}
                onClick={() => actions.navigate({ view: "new", projectPath: null, agentId: null })}
                className="size-7 shrink-0 text-sidebar-muted-foreground hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active pointer-coarse:after:min-w-9"
              >
                <SquarePenIcon />
              </Button>
            </Tip>
          </div>
          {scope === "verre" ? (
            <div className="mt-1 flex items-center px-1">
              <button
                type="button"
                onClick={() => setSidebarScope("all")}
                className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-sidebar-border/80 bg-sidebar-row-hover/70 px-2 text-xs text-sidebar-foreground/85 transition-colors hover:bg-sidebar-row-hover hover:text-sidebar-foreground"
              >
                <span>{t("sidebar.scopeVerreFull")}</span>
                <XIcon className="size-3 text-sidebar-muted-foreground" />
              </button>
            </div>
          ) : null}
        </div>
        <VirtualRows
          rows={rows}
          activeId={activeId}
          now={now}
          onToggleMore={toggleMore}
          onToggleSection={toggleSection}
          onToggleGroup={toggleGroup}
          onToggleChildren={toggleChildren}
        />
        <footer className="flex shrink-0 items-center justify-between gap-2 px-2 pt-1 pb-[calc(0.5rem+env(safe-area-inset-bottom))]">
          <div className="flex shrink-0 items-center gap-1">
            <Tip label={t("sidebar.settings")}>
              <button
                type="button"
                aria-label={t("sidebar.settings")}
                onClick={() => actions.navigate({ view: "settings", section: "general" })}
                className={cn(
                  "inline-flex size-8 shrink-0 cursor-pointer select-none items-center justify-center rounded-(--control-radius) text-sidebar-muted-foreground/80 outline-none transition-colors hover:bg-sidebar-row-hover hover:text-sidebar-foreground active:bg-sidebar-row-active focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
                  route.view === "settings" && "bg-sidebar-row-active text-sidebar-foreground",
                )}
              >
                <SettingsIcon className="size-4 shrink-0" />
              </button>
            </Tip>
            <UsageOverviewButton />
          </div>
          {connection !== "open" ? (
            <Tip label={t("conn.lost")}>
              <span className="me-1 inline-flex items-center">
                <span className="size-1.5 rounded-full bg-warning animate-status-pulse" aria-label={t("conn.lost")} />
              </span>
            </Tip>
          ) : null}
        </footer>
      </div>
      {renaming ? (
        <RenameDialog open onOpenChange={(open) => !open && setRenaming(null)} threadId={renaming.id} title={renaming.title} />
      ) : null}
    </RenameContext>
  );
}

interface ProjectEntry {
  project: Project;
  key: string;
  list: ThreadSummary[];
  latest: number;
  containsActive: boolean;
  /** Added by the user or pinned: listed even with no visible threads. */
  manual: boolean;
  /** Pinned, busy or holding the open thread: always in the main list. */
  sticky: boolean;
}
