import {
  BellIcon,
  BotIcon,
  ChevronDownIcon,
  CircleCheckIcon,
  DownloadIcon,
  ExternalLinkIcon,
  FolderOpenIcon,
  GlobeIcon,
  HardDriveIcon,
  InfoIcon,
  KeyboardIcon,
  KeyRoundIcon,
  MessageSquareIcon,
  MicIcon,
  MonitorIcon,
  MoonIcon,
  PaletteIcon,
  RefreshCwIcon,
  RotateCcwIcon,
  SlidersHorizontalIcon,
  SmartphoneIcon,
  SunIcon,
  Trash2Icon,
} from "lucide-react";
import { type ReactNode, useCallback, useEffect, useId, useRef, useState } from "react";
import { client } from "~/api/client";
import type {
  AgentInfo,
  AgentSettings,
  BadgeClearMode,
  BadgeScope,
  NotificationMode,
  NotificationSettings,
  Pairing,
  Settings,
  StorageKind,
  StorageStatus,
  VoiceSettings,
} from "~/api/types";
import { RpcFailure } from "~/api/protocol";
import type { PushStatus } from "~/api/bindings/PushStatus";
import type { RemoteSetParams } from "~/api/bindings/RemoteSetParams";
import type { TailscaleStatus } from "~/api/bindings/TailscaleStatus";
import { htmlLangTag, LOCALE_LABELS, LOCALES, useLang, useT } from "~/i18n";
import { canPickSystemFolder, getLaunchAtLogin, pickSystemFolder, setLaunchAtLogin, useDesktopChrome } from "~/lib/desktopChrome";
import { formatBytes, relativeTime, shortVersion } from "~/lib/format";
import { disablePush, enablePush, pushBlocker } from "~/lib/push";
import {
  COMMANDS,
  type CommandId,
  bindingProblem,
  defaultBinding,
  formatShortcut,
  isBareShortcut,
  SEND_KEYS,
  type SendKey,
  shortcutFromEvent,
  useBinding,
} from "~/lib/keyboard";
import {
  hasPopup,
  hasSound,
  playNotificationChime,
  resolvedNotificationSettings,
  unlockNotificationAudio,
} from "~/lib/notifications";
import { cn, copyText, isMac } from "~/lib/utils";
import {
  type BypassMemoryScope,
  type ChatWidth,
  type FontScale,
  type FontStyle,
  type LanguagePref,
  type SidebarOrder,
  type ThemePref,
  type UsageDisplay,
  fontScaleForSize,
  MAX_CHAT_FONT_SIZE,
  MIN_CHAT_FONT_SIZE,
  setBypassMemoryScope,
  setChatFontSize,
  setChatWidth,
  setCodeWrap,
  setComposerShowContext,
  setComposerShowLimits,
  setFontMono,
  setFontSans,
  setFontScale,
  setFontStyle,
  setHideDisabledAgentHistory,
  setKeybinding,
  setLanguage,
  setPaperGrain,
  resetKeybindings,
  setSendKey,
  setSidebarActivityDays,
  setSidebarOrder,
  setTheme,
  setUsageDisplay,
  usePrefs,
} from "~/state/prefs";
import { type SettingsSection, actions, useIsLocalDesktop, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { AgentIcon } from "../AgentIcon";
import { FolderBrowser } from "../FolderBrowser";
import { BUILTIN_AGENT_IDS, CustomAgents } from "./CustomAgents";
import { SignInMethods } from "../SignIn";
import { voiceModelDescription, voiceModelLabel, voiceProgressLabel } from "../chat/VoiceButton";
import { limitBarTone, limitTone, rateLimitSource, resetLabel, shortLimitLabel, shownPercent, snapshotAge } from "../chat/RateLimits";
import { QrCodeSvg } from "../QrCode";
import { MobileSidebarButton } from "../Shell";
import { useHeaderChromeClass, useWindowDragProps } from "../WindowChrome";
import { ThemeGallery } from "./ThemeStudio";
import { FontPicker } from "./FontPicker";
import { useNow } from "../hooks";
import { Button } from "../ui/button";
import {
  Menu,
  MenuPopup,
  MenuRadioGroup,
  MenuRadioItem,
  MenuTrigger,
  Tip,
} from "../ui/overlay";
import { Badge, Input, Kbd, Label, Spinner, Switch, Textarea } from "../ui/primitives";
import { Segmented } from "../ui/segmented";

const SECTIONS: { id: SettingsSection; icon: typeof BotIcon }[] = [
  { id: "general", icon: SlidersHorizontalIcon },
  { id: "threads", icon: MessageSquareIcon },
  { id: "appearance", icon: PaletteIcon },
  { id: "notifications", icon: BellIcon },
  { id: "keyboard", icon: KeyboardIcon },
  { id: "agents", icon: BotIcon },
  { id: "voice", icon: MicIcon },
  { id: "remote", icon: GlobeIcon },
  { id: "storage", icon: HardDriveIcon },
  { id: "about", icon: InfoIcon },
];

export function SettingsView({ section }: { section: SettingsSection }) {
  const t = useT();
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("main-full");
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <header {...drag} className={cn("flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 px-(--workspace-gutter)", chromeClass)}>
        <MobileSidebarButton />
        <h1 className="text-sm font-medium">{t("settings.title")}</h1>
      </header>
      <div className="flex min-h-0 flex-1 flex-col md:flex-row">
        <nav className="flex shrink-0 gap-1 overflow-x-auto border-b px-(--workspace-gutter) pb-2 [scrollbar-width:none] md:w-52 md:flex-col md:border-b-0 md:px-3 md:pb-0">
          {SECTIONS.map(({ id, icon: Icon }) => (
            <button
              key={id}
              type="button"
              aria-current={section === id ? "page" : undefined}
              onClick={() => actions.navigate({ view: "settings", section: id }, true)}
              className={cn(
                "flex h-8 shrink-0 items-center gap-2.5 rounded-md px-2.5 text-sm font-medium text-foreground/80 hover:bg-accent hover:text-foreground",
                section === id && "bg-accent text-foreground",
              )}
            >
              <Icon className="size-4 text-muted-foreground" />
              <span className="truncate">{t(`settings.${id}`)}</span>
            </button>
          ))}
        </nav>
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto w-full max-w-2xl px-(--workspace-gutter) pt-2 pb-16 md:pt-0">
            {section === "general" ? <GeneralSection /> : null}
            {section === "threads" ? <ThreadsSection /> : null}
            {section === "appearance" ? <AppearanceSection /> : null}
            {section === "notifications" ? <NotificationsSection /> : null}
            {section === "keyboard" ? <KeyboardSection /> : null}
            {section === "agents" ? <AgentsSection /> : null}
            {section === "voice" ? <VoiceSection /> : null}
            {section === "remote" ? <RemoteSection /> : null}
            {section === "storage" ? <StorageSection /> : null}
            {section === "about" ? <AboutSection /> : null}
          </div>
        </div>
      </div>
    </div>
  );
}

function SectionTitle({ title, action }: { title: string; action?: ReactNode }) {
  return (
    <div className="mb-3 flex items-center justify-between gap-3">
      <h2 className="text-base font-semibold">{title}</h2>
      {action}
    </div>
  );
}

function Group({ children, className }: { children: ReactNode; className?: string }) {
  return <div className={cn("divide-y divide-border/50 overflow-hidden rounded-xl border border-border/60 bg-card/40 shadow-xs/5", className)}>{children}</div>;
}

function Row({ label, hint, labelId, children }: { label: ReactNode; hint?: ReactNode; labelId?: string; children?: ReactNode }) {
  return (
    <div className="@container">
      <div className="flex flex-col gap-3 px-4 py-3 @min-[32rem]:grid @min-[32rem]:grid-cols-[minmax(0,1fr)_auto] @min-[32rem]:items-center @min-[32rem]:gap-8">
        <div className="min-w-0">
          <div id={labelId} className="text-sm font-medium text-foreground">{label}</div>
          {hint ? <div className="mt-0.5 max-w-2xl text-pretty text-xs text-muted-foreground">{hint}</div> : null}
        </div>
        {children ? <div className="flex shrink-0 items-center gap-2 @max-[32rem]:self-end">{children}</div> : null}
      </div>
    </div>
  );
}

function countdown(ms: number) {
  const seconds = Math.max(0, Math.round(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

export function displayPath(path: string | null) {
  return path?.startsWith("\\\\?\\") ? path.slice(4) : (path ?? "");
}

function useSettings() {
  const settings = useStore((s) => s.settings);
  useEffect(() => {
    client()
      .request("settings.get", {})
      .then(actions.setSettings)
      .catch((error) => toast.error(errorMessage(error)));
  }, []);
  const update = async (patch: unknown) => {
    try {
      const next = await client().request("settings.update", { patch: patch as never });
      actions.setSettings(next);
      return next;
    } catch (error) {
      toast.error(errorMessage(error));
      return null;
    }
  };
  return { settings, update };
}

function AgentsSection() {
  const t = useT();
  const agents = useStore((s) => s.agents);
  const { settings, update } = useSettings();
  const [refreshing, setRefreshing] = useState(false);
  const [showMoreAgents, setShowMoreAgents] = useState(false);
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const isCustom = (id: string) => !BUILTIN_AGENT_IDS.includes(id) && (settings?.customAcpAgents.some((c) => c.id === id) ?? false);
  const listed = agents.filter((agent, index) => agents.findIndex((other) => other.id === agent.id) === index);
  const isPrimaryAgent = (agent: AgentInfo) =>
    agent.installed || isCustom(agent.id) || Boolean(settings?.agents[agent.id]?.binaryPath);
  const installedAgents = listed.filter(isPrimaryAgent);
  const uninstalledAgents = listed.filter((agent) => !isPrimaryAgent(agent));
  const expandedMore = showMoreAgents || installedAgents.length === 0;
  return (
    <section>
      <SectionTitle
        title={t("settings.agents")}
        action={
          <Button
            size="sm"
            variant="outline"
            disabled={refreshing}
            onClick={() => {
              setRefreshing(true);
              actions
                .refreshAgents()
                .catch((error) => toast.error(errorMessage(error)))
                .finally(() => setRefreshing(false));
            }}
          >
            {refreshing ? <Spinner className="size-3.5" /> : <RefreshCwIcon />}
            {t("settings.refreshAgents")}
          </Button>
        }
      />
      {remoteClient ? <p className="mb-3 text-xs text-muted-foreground">{t("settings.remoteReadOnly")}</p> : null}
      <div className="flex flex-col gap-3">
        {installedAgents.map((agent) => (
          <AgentCard key={agent.id} agent={agent} settings={settings?.agents[agent.id]} custom={isCustom(agent.id)} onSave={update} readOnly={remoteClient} />
        ))}
      </div>
      {uninstalledAgents.length > 0 ? (
        <div className="mt-4">
          <button
            type="button"
            aria-expanded={expandedMore}
            onClick={() => setShowMoreAgents((open) => !open)}
            className="flex cursor-pointer items-center gap-2 rounded-md py-1.5 text-xs font-medium text-muted-foreground hover:text-foreground"
          >
            <ChevronDownIcon className={cn("size-3.5 transition-transform", !expandedMore && "-rotate-90")} />
            {t("settings.moreAgents", { n: uninstalledAgents.length })}
          </button>
          {expandedMore ? (
            <div className="mt-2 flex flex-col gap-3">
              {uninstalledAgents.map((agent) => (
                <AgentCard key={agent.id} agent={agent} settings={settings?.agents[agent.id]} custom={isCustom(agent.id)} onSave={update} readOnly={remoteClient} />
              ))}
            </div>
          ) : null}
        </div>
      ) : null}
      <CustomAgents
        settings={settings}
        readOnly={remoteClient}
        reservedIds={[...new Set([...BUILTIN_AGENT_IDS, ...listed.filter((agent) => !isCustom(agent.id)).map((agent) => agent.id)])]}
        onSave={async (patch) => {
          const next = await update(patch);
          if (next) {
            const refreshed = await client().request("agents.refresh", {}).catch(() => null);
            if (refreshed) useStore.setState({ agents: refreshed.agents });
          }
          return next;
        }}
      />
    </section>
  );
}

function AgentCard({
  agent,
  settings,
  custom,
  onSave,
  readOnly,
}: {
  agent: AgentInfo;
  settings: AgentSettings | undefined;
  custom: boolean;
  onSave: (patch: unknown) => Promise<Settings | null>;
  readOnly: boolean;
}) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const current: AgentSettings = settings ?? { enabled: true, binaryPath: null, extraArgs: [], env: {} };
  const [binary, setBinary] = useState(current.binaryPath ?? "");
  const [args, setArgs] = useState(current.extraArgs.join("\n"));
  const [env, setEnv] = useState(Object.entries(current.env).map(([k, v]) => `${k}=${v}`).join("\n"));

  useEffect(() => {
    setBinary(current.binaryPath ?? "");
    setArgs(current.extraArgs.join("\n"));
    setEnv(Object.entries(current.env).map(([k, v]) => `${k}=${v}`).join("\n"));
  }, [settings]);

  const provider = agent.auth.provider;
  const authBadge = provider && agent.auth.state !== "required" ? (
    <Badge variant="info">{t("settings.via", { provider })}</Badge>
  ) : agent.auth.state === "ok" ? (
    <Badge variant="success">{agent.auth.account ?? t("settings.authOk")}</Badge>
  ) : agent.auth.state === "required" ? (
      <Badge variant="warning">
        <KeyRoundIcon />
        {t("settings.authRequired")}
      </Badge>
    ) : null;

  const save = () => {
    const envMap: Record<string, string> = {};
    for (const line of env.split("\n")) {
      const index = line.indexOf("=");
      if (index > 0) envMap[line.slice(0, index).trim()] = line.slice(index + 1);
    }
    void onSave({
      agents: {
        [agent.id]: {
          enabled: current.enabled,
          binaryPath: binary.trim() || null,
          extraArgs: args.split("\n").map((a) => a.trim()).filter(Boolean),
          env: envMap,
        },
      },
    });
  };

  return (
    <Group>
      <div className="flex items-center gap-3 px-4 py-3">
        <AgentIcon agentId={agent.id} className="size-6" />
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-sm font-medium">{agent.name}</span>
            {agent.version ? <span className="text-xs tabular-nums text-muted-foreground" title={agent.version}>{shortVersion(agent.version)}</span> : null}
            {custom ? <Badge variant="outline">{t("settings.customAgent")}</Badge> : null}
            {!current.enabled ? <Badge variant="secondary">{t("settings.disabled")}</Badge> : null}
            {agent.installed ? authBadge : <Badge variant="error">{t("settings.notInstalled")}</Badge>}
          </div>
          {provider ? (
            <div className="mt-0.5 truncate text-xs text-muted-foreground">
              {t("settings.routing", { provider })}
              {agent.auth.endpoint ? <span className="font-mono text-[11px]"> · {agent.auth.endpoint}</span> : null}
              {agent.auth.account ? <span className="text-muted-foreground/70"> · {t("settings.localSignIn", { account: agent.auth.account })}</span> : null}
            </div>
          ) : null}
          <div className="mt-0.5 truncate font-mono text-[11px] text-muted-foreground" title={agent.path ?? undefined}>
            {displayPath(agent.path) || "—"}
          </div>
          {agent.error ? <div className="mt-0.5 text-xs text-destructive-foreground">{agent.error}</div> : null}
        </div>
        <Switch checked={current.enabled} disabled={readOnly} aria-label={t("settings.enabled")} onCheckedChange={(enabled) => void onSave({ agents: { [agent.id]: { ...current, enabled } } })} />
      </div>
      {agent.installed && agent.rateLimits && agent.rateLimits.length > 0 ? <AgentRateLimits agent={agent} /> : null}
      {agent.installed && (agent.auth.state === "required" || (agent.auth.state !== "ok" && agent.auth.methods.length > 0)) ? (
        <div className={cn("flex flex-col gap-2 px-4 py-2.5", agent.auth.state === "required" && "bg-warning-surface/50")}>
          <span className="text-xs text-muted-foreground">{t(agent.auth.state === "required" ? "composer.signInHint" : "settings.signInOptional", { agent: agent.name })}</span>
          <SignInMethods agent={agent} size="xs" />
        </div>
      ) : null}
      <button
        type="button"
        disabled={readOnly}
        onClick={() => setOpen(!open)}
        className="flex w-full items-center gap-2 px-4 py-2 text-left disabled:cursor-default disabled:opacity-60 text-xs font-medium text-muted-foreground hover:bg-accent/50 hover:text-foreground"
      >
        <ChevronDownIcon className={cn("size-3.5 transition-transform", !open && "-rotate-90")} />
        {t("settings.binaryOverride")} · {t("settings.extraArgs")} · {t("settings.env")}
      </button>
      {open ? (
        <div className="flex flex-col gap-3 px-4 py-3">
          <div className="flex flex-col gap-1.5">
            <Label>{t("settings.binaryOverride")}</Label>
            <Input value={binary} placeholder={agent.path ?? ""} onChange={(e) => setBinary(e.target.value)} className="font-mono text-xs sm:text-xs" />
            <span className="text-xs text-muted-foreground">{t("settings.binaryOverrideHint")}</span>
          </div>
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="flex flex-col gap-1.5">
              <Label>{t("settings.extraArgs")}</Label>
              <Textarea rows={3} value={args} onChange={(e) => setArgs(e.target.value)} />
              <span className="text-xs text-muted-foreground">{t("settings.extraArgsHint")}</span>
            </div>
            <div className="flex flex-col gap-1.5">
              <Label>{t("settings.env")}</Label>
              <Textarea rows={3} value={env} onChange={(e) => setEnv(e.target.value)} />
              <span className="text-xs text-muted-foreground">{t("settings.envHint")}</span>
            </div>
          </div>
          <div className="flex justify-end">
            <Button size="sm" onClick={save}>
              {t("common.save")}
            </Button>
          </div>
        </div>
      ) : null}
    </Group>
  );
}

function AgentRateLimits({ agent }: { agent: AgentInfo }) {
  const t = useT();
  const display = usePrefs((s) => s.usageDisplay);
  const now = useNow(30_000);
  const { limits, updatedAt, provider, source } = rateLimitSource(null, agent);
  const labels = limits.map((limit) => limit.label);
  const age = snapshotAge(updatedAt, now, t);
  return (
    <div className="flex flex-col gap-1.5 px-4 py-2.5">
      {limits.map((limit) => {
        const percent = shownPercent(limit, display);
        const reset = resetLabel(limit, now, t);
        return (
          <div key={limit.label} className="flex flex-col gap-0.5">
            <div className="flex items-center gap-3 text-xs tabular-nums">
              <span className="w-24 min-w-0 truncate text-muted-foreground" title={limit.label}>
                {shortLimitLabel(limit.label, labels)}
              </span>
              <div className="h-1 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
                <div className={cn("h-full rounded-full", limitBarTone(limit))} style={{ width: `${percent}%` }} />
              </div>
              <span className={cn("w-20 shrink-0 text-right", limitTone(limit))}>
                {t(display === "used" ? "usage.used" : "usage.remaining", { n: percent })}
              </span>
              <span className="w-28 min-w-0 truncate text-right text-muted-foreground/80">{reset ?? ""}</span>
            </div>
            {limit.detail ? <div className="text-[11px] text-muted-foreground/75">{limit.detail}</div> : null}
          </div>
        );
      })}
      {age || source || provider ? (
        <div className="text-[11px] text-muted-foreground/80">
          {[source, age, provider ? t("usage.viaLocal", { provider }) : null].filter(Boolean).join(" · ")}
        </div>
      ) : null}
    </div>
  );
}

function formatMb(bytes: number) {
  return `${Math.max(1, Math.round(bytes / (1024 * 1024)))} MB`;
}

function VoiceSection() {
  const t = useT();
  const voice = useStore((s) => s.voice);
  const progress = useStore((s) => s.voiceProgress);
  const { settings, update } = useSettings();
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const [pendingModel, setPendingModel] = useState<string | null>(null);
  const editable = !remoteClient && !!settings;

  useEffect(() => {
    void actions.refreshVoice();
  }, []);

  const installing = !!voice?.installing || (!!progress && !progress.done);
  const percent = progress && progress.totalBytes > 0 ? Math.min(100, Math.round((progress.downloadedBytes / progress.totalBytes) * 100)) : 0;

  const saveVoice = async (patch: Partial<VoiceSettings>): Promise<boolean> => {
    const updated = await update({ voice: patch });
    if (!updated) return false;
    await actions.refreshVoice();
    return true;
  };
  const optional = (value: string) => value.trim() || null;

  const models = voice?.models ?? [];
  const busy = remoteClient || installing;

  return (
    <section className="flex flex-col gap-6">
      <div>
        <SectionTitle title={t("settings.voice")} action={voice?.mode === "endpoint" ? <Badge variant="info">{t("voice.endpointActive")}</Badge> : undefined} />
        {remoteClient ? <p className="mb-3 text-xs text-muted-foreground">{t("settings.hostOnly")}</p> : null}
        <SubTitle first>{t("voice.models")}</SubTitle>
        <Group>
          {models.length === 0 ? (
            <Row label={<span className="text-muted-foreground">{voice ? voice.modelName : t("common.loading")}</span>} />
          ) : null}
          {models.map((model) => {
            const pending = installing && (pendingModel ?? voice?.activeModelId) === model.id;
            return (
              <Row
                key={model.id}
                label={
                  <span className="flex flex-wrap items-center gap-2">
                    <span>{voiceModelLabel(t, model)}</span>
                    {model.installed && model.active ? (
                      <Badge variant="success">{t("voice.active")}</Badge>
                    ) : model.installed ? (
                      <Badge variant="secondary">{t("voice.installed")}</Badge>
                    ) : (
                      <Badge variant="outline">{t("voice.notInstalled")}</Badge>
                    )}
                  </span>
                }
                hint={
                  model.installed
                    ? `${voiceModelDescription(t, model)} · ${t("voice.diskUsage", { size: formatMb(model.installedBytes) })}`
                    : voiceModelDescription(t, model)
                }
              >
                {pending ? (
                  <Button size="sm" disabled>
                    <Spinner className="size-3.5" />
                    {percent}%
                  </Button>
                ) : model.installed ? (
                  <>
                    {model.active ? null : (
                      <Button size="sm" variant="outline" disabled={busy} onClick={() => void actions.useVoiceModel(model.id)}>
                        {t("voice.use")}
                      </Button>
                    )}
                    <Button size="sm" variant="destructive-outline" disabled={busy} onClick={() => void actions.uninstallVoice(model.id)}>
                      <Trash2Icon />
                      {t("voice.uninstall")}
                    </Button>
                  </>
                ) : (
                  <Button
                    size="sm"
                    variant={model.active ? "default" : "outline"}
                    disabled={busy || voice?.supported === false}
                    onClick={() => {
                      setPendingModel(model.id);
                      void actions.installVoice(model.id).finally(() => setPendingModel(null));
                    }}
                  >
                    <DownloadIcon />
                    {t("voice.download")}
                  </Button>
                )}
              </Row>
            );
          })}
          {installing ? (
            <div className="flex flex-col gap-1.5 px-4 py-3">
              <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div className="h-full bg-primary transition-[width]" style={{ width: `${percent}%` }} />
              </div>
              <div className="flex items-center justify-between text-xs tabular-nums text-muted-foreground">
                <span>{voiceProgressLabel(t, progress?.stage)}</span>
                <span>
                  {progress?.totalBytes ? `${formatMb(progress.downloadedBytes)} / ${formatMb(progress.totalBytes)}` : `${percent}%`}
                </span>
              </div>
            </div>
          ) : null}
          {voice?.error ? <div className="px-4 py-2.5 text-xs text-destructive-foreground">{voice.error}</div> : null}
        </Group>
      </div>
      <div>
        <SubTitle first>{t("voice.recognition")}</SubTitle>
        <Group>
          {voice?.languageHint ? (
            <Row label={t("voice.language")} labelId="voice-language">
              <VoiceLanguageSelect value={settings?.voice.language ?? null} disabled={!editable} onChange={(language) => void saveVoice({ language })} />
            </Row>
          ) : null}
          <Row label={t("voice.developerTerms")} hint={t("voice.developerTermsHint")}>
            <Switch
              checked={settings?.voice.developerTerms ?? true}
              disabled={!editable}
              aria-label={t("voice.developerTerms")}
              onCheckedChange={(developerTerms) => void saveVoice({ developerTerms })}
            />
          </Row>
          <Row label={t("voice.removeFillers")} hint={t("voice.removeFillersHint")}>
            <Switch
              checked={settings?.voice.removeFillers ?? false}
              disabled={!editable}
              aria-label={t("voice.removeFillers")}
              onCheckedChange={(removeFillers) => void saveVoice({ removeFillers })}
            />
          </Row>
        </Group>
      </div>
      <div>
        <SubTitle first>{t("voice.terms")}</SubTitle>
        <Group>
          <Field hint={t("voice.termsHint")}>
            <CommitText
              multiline
              rows={5}
              label={t("voice.terms")}
              value={(settings?.voice.terms ?? []).join("\n")}
              disabled={!editable}
              placeholder={"Tailscale\n克劳德 = Claude"}
              onCommit={(text) => saveVoice({ terms: text.split("\n").map((line) => line.trim()).filter(Boolean) })}
            />
          </Field>
        </Group>
      </div>
      <div>
        <SubTitle first>{t("voice.cleanup")}</SubTitle>
        <Group>
          <Field label={t("voice.cleanupUrl")} hint={t("voice.cleanupUrlHint")}>
            <CommitText
              label={t("voice.cleanupUrl")}
              value={settings?.voice.cleanupUrl ?? ""}
              disabled={!editable}
              placeholder="http://127.0.0.1:11434/v1/chat/completions"
              onCommit={(value) => saveVoice({ cleanupUrl: optional(value) })}
            />
          </Field>
          <Field label={t("voice.modelName")}>
            <CommitText
              label={t("voice.modelName")}
              value={settings?.voice.cleanupModel ?? ""}
              disabled={!editable}
              placeholder="qwen2.5:3b"
              onCommit={(value) => saveVoice({ cleanupModel: optional(value) })}
            />
          </Field>
          <Field label={t("voice.cleanupInstructions")}>
            <CommitText
              multiline
              rows={2}
              label={t("voice.cleanupInstructions")}
              prose
              value={settings?.voice.cleanupInstructions ?? ""}
              disabled={!editable}
              placeholder={t("voice.cleanupInstructionsPlaceholder")}
              onCommit={(value) => saveVoice({ cleanupInstructions: optional(value) })}
            />
          </Field>
        </Group>
      </div>
      <div>
        <SubTitle first>{t("voice.endpointSection")}</SubTitle>
        <Group>
          <Field label={t("voice.endpointUrl")} hint={t("voice.endpointUrlHint")}>
            <CommitText
              label={t("voice.endpointUrl")}
              value={settings?.voice.endpointUrl ?? ""}
              disabled={!editable}
              placeholder="http://127.0.0.1:8080/v1/audio/transcriptions"
              onCommit={(value) => saveVoice({ endpointUrl: optional(value) })}
            />
          </Field>
          <Field label={t("voice.modelName")}>
            <CommitText
              label={t("voice.modelName")}
              value={settings?.voice.endpointModel ?? ""}
              disabled={!editable}
              placeholder="whisper-1"
              onCommit={(value) => saveVoice({ endpointModel: optional(value) })}
            />
          </Field>
        </Group>
      </div>
    </section>
  );
}

const VOICE_LANGUAGES = ["zh", "en", "ja", "ko", "yue"] as const;
const VOICE_LANGUAGE_NAMES: Record<(typeof VOICE_LANGUAGES)[number], string> = {
  zh: "中文",
  en: "English",
  ja: "日本語",
  ko: "한국어",
  yue: "粵語",
};

function VoiceLanguageSelect({ value, disabled, onChange }: { value: string | null; disabled: boolean; onChange: (value: string | null) => void }) {
  const t = useT();
  const current = (VOICE_LANGUAGES as readonly string[]).includes(value ?? "") ? (value as (typeof VOICE_LANGUAGES)[number]) : null;
  return (
    <Menu>
      <MenuTrigger disabled={disabled} aria-labelledby="voice-language" render={<Button size="sm" variant="outline" className="min-w-32 justify-between" />}>
        <span className="truncate">{current ? VOICE_LANGUAGE_NAMES[current] : t("voice.languageAuto")}</span>
        <ChevronDownIcon className="size-3.5 opacity-70" />
      </MenuTrigger>
      <MenuPopup align="end" className="w-40">
        <MenuRadioGroup value={current ?? "auto"} onValueChange={(next: string) => onChange(next === "auto" ? null : next)}>
          <MenuRadioItem value="auto">{t("voice.languageAuto")}</MenuRadioItem>
          {VOICE_LANGUAGES.map((id) => (
            <MenuRadioItem key={id} value={id}>
              {VOICE_LANGUAGE_NAMES[id]}
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
      </MenuPopup>
    </Menu>
  );
}

function Field({ label, hint, children }: { label?: string; hint?: string; children: ReactNode }) {
  return (
    <div className="flex flex-col gap-1.5 px-4 py-3">
      {label ? <Label>{label}</Label> : null}
      {children}
      {hint ? <span className="text-xs text-muted-foreground">{hint}</span> : null}
    </div>
  );
}

/** A text setting that saves when it loses focus and reverts to the last saved value if rejected. */
function CommitText({
  label,
  value,
  disabled,
  placeholder,
  multiline,
  prose,
  rows,
  onCommit,
}: {
  label: string;
  value: string;
  disabled: boolean;
  placeholder: string;
  multiline?: boolean;
  prose?: boolean;
  rows?: number;
  onCommit: (value: string) => Promise<boolean> | boolean | void;
}) {
  const [draft, setDraft] = useState(value);
  const focusedRef = useRef(false);
  const draftRef = useRef(value);
  const latestValueRef = useRef(value);
  latestValueRef.current = value;

  useEffect(() => {
    if (!focusedRef.current) {
      draftRef.current = value;
      setDraft(value);
    }
  }, [value]);

  const commit = () => {
    focusedRef.current = false;
    const submitted = draftRef.current;
    if (submitted === latestValueRef.current) return;
    void Promise.resolve(onCommit(submitted)).then((saved) => {
      if (saved === false && !focusedRef.current && draftRef.current === submitted) {
        draftRef.current = latestValueRef.current;
        setDraft(latestValueRef.current);
      }
    });
  };
  const shared = {
    value: draft,
    disabled,
    placeholder,
    "aria-label": label,
    onFocus: () => {
      focusedRef.current = true;
    },
    onBlur: commit,
    className: prose ? undefined : "font-mono text-xs sm:text-xs",
  };
  const updateDraft = (next: string) => {
    draftRef.current = next;
    setDraft(next);
  };
  return multiline ? (
    <Textarea {...shared} rows={rows} onChange={(event) => updateDraft(event.target.value)} />
  ) : (
    <Input {...shared} onChange={(event) => updateDraft(event.target.value)} onKeyDown={(event) => event.key === "Enter" && !event.nativeEvent.isComposing && event.currentTarget.blur()} />
  );
}

function CloseToTraySetting() {
  const t = useT();
  const { settings, update } = useSettings();
  const [saving, setSaving] = useState(false);
  const label = t("settings.keepRunning");
  return (
    <Row label={label} hint={t("settings.keepRunningHint")}>
      <Switch
        aria-label={label}
        checked={settings?.closeToTray ?? false}
        disabled={!settings || saving}
        onCheckedChange={(closeToTray) => {
          setSaving(true);
          void update({ closeToTray }).finally(() => setSaving(false));
        }}
      />
    </Row>
  );
}

function RemoteResumeSetting({ error }: { error: string | null }) {
  const t = useT();
  const { settings, update } = useSettings();
  const [saving, setSaving] = useState(false);
  const label = t("settings.remoteResume");
  return (
    <Row
      label={label}
      hint={<>
        {t("settings.remoteResumeHint")}
        {error ? <span role="alert" className="mt-0.5 block text-destructive-foreground">{t("settings.remoteResumeFailed", { error })}</span> : null}
      </>}
    >
      <Switch
        aria-label={label}
        checked={settings?.remoteResume ?? false}
        disabled={!settings || saving}
        onCheckedChange={(remoteResume) => {
          setSaving(true);
          void update({ remoteResume }).finally(() => setSaving(false));
        }}
      />
    </Row>
  );
}

/** The system's login items are the only record; Verre keeps no copy of this choice. */
function LaunchAtLoginSetting() {
  const t = useT();
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [saving, setSaving] = useState(false);
  useEffect(() => {
    void getLaunchAtLogin().then(setEnabled);
  }, []);
  if (enabled === null) return null;
  const label = t("settings.launchAtLogin");
  return (
    <Row label={label} hint={t("settings.launchAtLoginHint")}>
      <Switch
        aria-label={label}
        checked={enabled}
        disabled={saving}
        onCheckedChange={(next) => {
          setSaving(true);
          setLaunchAtLogin(next)
            .then(setEnabled)
            .catch((error) => toast.error(errorMessage(error)))
            .finally(() => setSaving(false));
        }}
      />
    </Row>
  );
}

function RemoteSection() {
  const t = useT();
  const remote = useStore((s) => s.remote);
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const [pairing, setPairing] = useState<Pairing | null>(null);
  const [externalUrl, setExternalUrl] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const requestedPairing = useRef(false);
  const now = useNow(1000);

  const refresh = () => {
    setError(null);
    setBusy(true);
    client()
      .request("remote.status", {})
      .then((status) => useStore.setState({ remote: status }))
      .catch((failure) => setError(errorMessage(failure)))
      .finally(() => setBusy(false));
  };
  useEffect(refresh, []);

  const set = (params: RemoteSetParams) => {
    setError(null);
    setBusy(true);
    client()
      .request("remote.set", params)
      .then((status) => {
        useStore.setState({ remote: status });
        if (!status.enabled) setPairing(null);
      })
      .catch((failure) => setError(errorMessage(failure)))
      .finally(() => setBusy(false));
  };

  const createPairing = () => {
    setError(null);
    setBusy(true);
    client()
      .request("remote.createPairing", {})
      .then((result) => {
        useStore.setState((state) => ({
          remote: state.remote && { ...state.remote, pairingExpiresAt: result.expiresAt },
        }));
        setPairing(result);
      })
      .catch((failure) => setError(errorMessage(failure)))
      .finally(() => setBusy(false));
  };

  const address = remote?.externalUrl ?? remote?.tailscale.serveUrl ?? remote?.lanUrl;
  const tailscaleSetup = !!remote && !remoteClient && !address && !tailscaleReady(remote.tailscale);
  useEffect(() => {
    if (!tailscaleSetup) return;
    const recheck = () => {
      void client()
        .request("remote.status", {})
        .then((status) => useStore.setState({ remote: status }))
        .catch(() => undefined);
    };
    window.addEventListener("focus", recheck);
    return () => window.removeEventListener("focus", recheck);
  }, [tailscaleSetup]);
  useEffect(() => {
    if (address && !remoteClient && !requestedPairing.current && new URLSearchParams(location.search).get("pairing") === "1") {
      requestedPairing.current = true;
      createPairing();
    }
  }, [address, remoteClient]);

  if (!remote) return error ? (
    <div className="flex items-center justify-between gap-3">
      <p role="alert" className="text-sm text-destructive-foreground">{error}</p>
      <Button size="sm" variant="outline" onClick={refresh}>{t("common.retry")}</Button>
    </div>
  ) : <Spinner className="mx-auto my-10 block text-muted-foreground" />;
  const tailscale = remote.tailscale;
  const visiblePairing = pairing && pairing.expiresAt === remote.pairingExpiresAt ? pairing : null;
  return (
    <section className="flex flex-col gap-6">
      {!remoteClient ? <div>
        <SectionTitle title={t("settings.remote")} />
        {error ? <p role="alert" className="mb-3 rounded-lg border border-destructive/30 bg-error-surface px-3 py-2 text-sm text-destructive-foreground">{error}</p> : null}
        <Group>
          {remote.enabled ? <Row
            label={t("settings.remoteActive")}
            hint={address ? <>
              <span className="break-all font-mono">{address}</span>
              {remote.lanUrl ? <span className="mt-0.5 block text-warning-foreground">{t("settings.lanActiveHint")}</span> : null}
            </> : t("settings.tailscaleStopped")}
          >
            <Button size="sm" variant="outline" disabled={busy} onClick={() => set({ enabled: false, tailscaleServe: false, lan: false })}>
              {t("settings.remoteStop")}
            </Button>
          </Row> : null}
          {!address ? <Row
            label={t("settings.tailscale")}
            hint={t("settings.remoteEnableHint")}
          >
            <Badge variant={!tailscale.installed ? "error" : tailscale.running ? "success" : "warning"}>
              {!tailscale.installed ? t("settings.tailscaleMissing") : tailscale.running ? t("settings.tailscaleRunning") : t("settings.tailscaleStopped")}
            </Badge>
            {tailscale.running ? <Button size="sm" variant="outline" disabled={busy} onClick={() => set({ enabled: true, tailscaleServe: true, lan: false })}>
              {t("settings.tailscaleServe")}
            </Button> : <Button size="sm" variant="outline" disabled={busy} onClick={refresh}>
              {t("settings.remoteRefresh")}
            </Button>}
          </Row> : null}
          {tailscaleSetup ? <TailscaleSetup tailscale={tailscale} /> : null}
          {!address ? <Row label={t("settings.lan")} hint={t("settings.lanHint")}>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => set({ enabled: true, tailscaleServe: false, lan: true })}>
              {t("settings.remoteStart")}
            </Button>
          </Row> : null}
          {!address ? <form className="grid gap-3 px-4 py-3" onSubmit={(event) => {
            event.preventDefault();
            if (!busy && externalUrl.trim()) set({ enabled: true, tailscaleServe: false, lan: false, externalUrl: externalUrl.trim() });
          }}>
            <div>
              <Label htmlFor="remote-proxy-url">{t("settings.remoteProxy")}</Label>
              <p id="remote-proxy-target" className="mt-0.5 text-xs text-muted-foreground">
                {t("settings.remoteProxyTarget", { target: `http://127.0.0.1:${remote.port}` })}
              </p>
            </div>
            <div className="flex items-center gap-2">
              <Input
                id="remote-proxy-url"
                type="url"
                aria-label={t("settings.remoteProxyUrl")}
                aria-describedby="remote-proxy-target"
                placeholder="https://verre.example.com"
                autoCapitalize="none"
                spellCheck={false}
                disabled={busy}
                value={externalUrl}
                onChange={(event) => setExternalUrl(event.target.value)}
              />
              <Button size="sm" variant="outline" type="submit" disabled={busy || !externalUrl.trim()}>
                {t("settings.remoteStart")}
              </Button>
            </div>
          </form> : null}
        </Group>
        <Group className="mt-4">
          <RemoteResumeSetting error={remote.resumeError} />
        </Group>
      </div> : null}

      {!remoteClient && address ? <div>
        <SectionTitle
          title={t("settings.pairDevice")}
          action={
            <Button size="sm" variant="outline" disabled={busy} onClick={createPairing}>
              <SmartphoneIcon />
              {visiblePairing ? t("settings.newCode") : t("settings.pairDevice")}
            </Button>
          }
        />
        {visiblePairing ? (
          <Group>
            <div className="flex flex-col items-center gap-5 px-4 py-5 sm:flex-row sm:items-start">
              {visiblePairing.expiresAt > now ? <>
                {visiblePairing.url ? <QrCodeSvg value={visiblePairing.url} size={148} margin={4} /> : null}
                <div className="flex min-w-0 flex-col items-center gap-2 sm:items-start">
                  <div className="font-mono text-3xl font-semibold tracking-[0.2em] tabular-nums">{visiblePairing.code}</div>
                  <p className="text-center text-xs text-muted-foreground sm:text-left">
                    {t("settings.pairHint", { time: countdown(visiblePairing.expiresAt - now) })}
                  </p>
                  {visiblePairing.url ? <Button size="sm" variant="outline" onClick={() => {
                    void copyText(visiblePairing.url!).then((ok) => ok && toast.success(t("common.copied")));
                  }}>{t("settings.remoteCopyLink")}</Button> : null}
                </div>
              </> : <p className="text-sm text-muted-foreground">{t("settings.pairExpired")}</p>}
            </div>
          </Group>
        ) : null}
      </div> : null}

      <div>
        <SectionTitle title={t("settings.devices")} />
        <Group>
          {remote.devices.length === 0 ? <Row label={<span className="text-muted-foreground">{t("settings.noDevices")}</span>} /> : null}
          {remote.devices.map((device) => (
            <Row
              key={device.id}
              label={
                <span className="flex items-center gap-2">
                  <SmartphoneIcon className="size-4 text-muted-foreground" />
                  {device.name}
                  {device.current ? <Badge variant="info">{t("settings.thisDevice")}</Badge> : null}
                </span>
              }
              hint={device.lastSeenAt ? t("settings.lastSeen", { time: relativeTime(device.lastSeenAt, t) }) : t("settings.neverSeen")}
            >
              <Button
                size="xs"
                variant="destructive-outline"
                onClick={() =>
                  void client()
                    .request("remote.revokeDevice", { deviceId: device.id })
                    .then((status) => useStore.setState({ remote: status }))
                    .catch((error) => toast.error(errorMessage(error)))
                }
              >
                {t("settings.revoke")}
              </Button>
            </Row>
          ))}
        </Group>
      </div>
    </section>
  );
}

function tailscaleReady(tailscale: TailscaleStatus) {
  return tailscale.installed && tailscale.running && tailscale.httpsReady;
}

/** First-run checklist; Verre can see whether the first two steps are done. */
function TailscaleSetup({ tailscale }: { tailscale: TailscaleStatus }) {
  const t = useT();
  const steps = [
    {
      done: tailscale.installed && tailscale.running,
      text: t("settings.tailscaleStepInstall"),
      link: { href: "https://tailscale.com/download", label: t("settings.tailscaleDownload") },
    },
    {
      done: tailscale.httpsReady,
      text: t("settings.tailscaleStepHttps"),
      link: { href: "https://login.tailscale.com/admin/dns", label: t("settings.tailscaleDnsSettings") },
    },
    {
      done: false,
      text: t("settings.tailscaleStepServe", { serve: t("settings.tailscaleServe"), pair: t("settings.pairDevice") }),
    },
  ];
  return (
    <ol className="grid gap-2 px-4 py-3 text-xs text-muted-foreground">
      {steps.map((step, index) => (
        <li key={index} className="flex items-start gap-2">
          {step.done ? (
            <CircleCheckIcon role="img" aria-label={t("settings.tailscaleStepDone")} className="mt-px size-3.5 shrink-0 text-success" />
          ) : (
            <span aria-hidden className="mt-px flex size-3.5 shrink-0 items-center justify-center rounded-full border border-border text-[0.5625rem] font-medium tabular-nums">
              {index + 1}
            </span>
          )}
          <span className="min-w-0 text-pretty">
            {step.text}
            {step.link ? <>
              {" "}
              <a
                href={step.link.href}
                target="_blank"
                rel="noreferrer noopener"
                className="inline-flex items-center gap-1 whitespace-nowrap text-foreground underline-offset-2 hover:underline"
              >
                {step.link.label}
                <ExternalLinkIcon aria-hidden className="size-3" />
              </a>
            </> : null}
          </span>
        </li>
      ))}
    </ol>
  );
}

const PRESET_DAYS = [7, 14, 30, 0];

function ActivityWindow() {
  const t = useT();
  const days = usePrefs((s) => s.sidebarActivityDays);
  const [custom, setCustom] = useState(!PRESET_DAYS.includes(days));
  const [draft, setDraft] = useState(String(days));
  useEffect(() => setDraft(String(days)), [days]);
  const commit = () => {
    const value = Math.round(Number(draft));
    if (Number.isFinite(value) && value > 0 && value !== days) setSidebarActivityDays(Math.min(value, 3650));
    else setDraft(String(days));
  };
  return (
    <div className="flex flex-wrap items-center justify-end gap-2">
      {custom ? (
        <span className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
          <Input
            type="number"
            min={1}
            max={3650}
            value={draft}
            aria-label={t("settings.activityCustomDays")}
            onChange={(event) => setDraft(event.target.value)}
            onBlur={commit}
            onKeyDown={(event) => event.key === "Enter" && commit()}
            className="h-7 w-16 text-right tabular-nums sm:h-7"
          />
          {t("settings.activityDaysUnit")}
        </span>
      ) : null}
      <Segmented<string>
        value={custom ? "custom" : String(days)}
        onChange={(value) => {
          if (value === "custom") {
            setCustom(true);
            return;
          }
          setCustom(false);
          setSidebarActivityDays(Number(value));
        }}
        options={[
          { value: "7", label: t("settings.activityDays", { n: 7 }) },
          { value: "14", label: t("settings.activityDays", { n: 14 }) },
          { value: "30", label: t("settings.activityDays", { n: 30 }) },
          { value: "0", label: t("settings.activityAll") },
          { value: "custom", label: t("settings.activityCustom") },
        ]}
      />
    </div>
  );
}

const EDITORS = ["auto", "cursor", "code", "zed", "system"] as const;

function EditorSelect({ value, disabled, onChange }: { value: string | null; disabled: boolean; onChange: (value: string | null) => void }) {
  const t = useT();
  const current = value ?? "auto";
  const known = (EDITORS as readonly string[]).includes(current);
  const label = (id: string) => t(`settings.editor.${id as (typeof EDITORS)[number]}`);
  return (
    <Menu>
      <MenuTrigger disabled={disabled} render={<Button size="sm" variant="outline" className="min-w-32 justify-between" />}>
        <span className="truncate">{known ? label(current) : current}</span>
        <ChevronDownIcon className="size-3.5 opacity-70" />
      </MenuTrigger>
      <MenuPopup align="end" className="w-44">
        <MenuRadioGroup value={current} onValueChange={(next: string) => onChange(next === "auto" ? null : next)}>
          {EDITORS.map((id) => (
            <MenuRadioItem key={id} value={id}>
              {label(id)}
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
      </MenuPopup>
    </Menu>
  );
}

function LanguageSelect({ value, labelledBy, onChange }: { value: LanguagePref; labelledBy: string; onChange: (value: LanguagePref) => void }) {
  const t = useT();
  const valueId = useId();
  const currentLabel = value === "system" ? t("settings.languageSystem") : LOCALE_LABELS[value];
  return (
    <Menu>
      <MenuTrigger aria-labelledby={`${labelledBy} ${valueId}`} render={<Button size="sm" variant="outline" className="min-w-36 justify-between" />}>
        <span id={valueId} lang={value === "system" ? undefined : htmlLangTag(value)} className="truncate">
          {currentLabel}
        </span>
        <ChevronDownIcon className="size-3.5 opacity-70" />
      </MenuTrigger>
      <MenuPopup align="end" className="w-44">
        <MenuRadioGroup value={value} onValueChange={(next: string) => onChange(next as LanguagePref)}>
          <MenuRadioItem value="system">{t("settings.languageSystem")}</MenuRadioItem>
          {LOCALES.map((code) => (
            <MenuRadioItem key={code} value={code} lang={htmlLangTag(code)}>
              {LOCALE_LABELS[code]}
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
      </MenuPopup>
    </Menu>
  );
}

function GeneralSection() {
  const t = useT();
  const languageLabelId = useId();
  const language = usePrefs((s) => s.language);
  const { settings, update } = useSettings();
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const { embeddedCore } = useDesktopChrome();
  const [idle, setIdle] = useState<string>("");
  useEffect(() => {
    if (settings) setIdle(String(settings.idleReleaseMinutes));
  }, [settings]);
  return (
    <section>
      <SectionTitle title={t("settings.general")} />
      <Group>
        <Row label={t("settings.language")} labelId={languageLabelId}>
          <LanguageSelect value={language} labelledBy={languageLabelId} onChange={setLanguage} />
        </Row>
      </Group>
      {remoteClient ? <p className="mt-4 mb-2 text-xs text-muted-foreground">{t("settings.hostOnly")}</p> : null}
      <Group className={remoteClient ? undefined : "mt-4"}>
        <Row label={t("settings.externalEditor")} hint={t("settings.externalEditorHint")}>
          <EditorSelect value={settings?.externalEditor ?? null} disabled={remoteClient || !settings} onChange={(externalEditor) => void update({ externalEditor })} />
        </Row>
        <Row label={t("settings.idleRelease")} hint={t("settings.idleReleaseHint")}>
          <Input
            type="number"
            min={0}
            disabled={remoteClient || !settings}
            value={idle}
            aria-label={t("settings.idleRelease")}
            onChange={(event) => setIdle(event.target.value)}
            onBlur={() => {
              const minutes = Math.max(0, Math.round(Number(idle) || 0));
              if (settings && minutes !== settings.idleReleaseMinutes) void update({ idleReleaseMinutes: minutes });
              else if (settings) setIdle(String(settings.idleReleaseMinutes));
            }}
            className="w-20 text-right tabular-nums"
          />
        </Row>
      </Group>
      {embeddedCore && !remoteClient ? (
        <>
          <SubTitle>{t("settings.background")}</SubTitle>
          <Group>
            <LaunchAtLoginSetting />
            <CloseToTraySetting />
          </Group>
        </>
      ) : null}
    </section>
  );
}

function SubTitle({ children, first }: { children: ReactNode; first?: boolean }) {
  return <h3 className={cn("mb-2 text-sm font-medium text-muted-foreground", !first && "mt-6")}>{children}</h3>;
}

function ThreadsSection() {
  const t = useT();
  const showLimits = usePrefs((s) => s.composerShowLimits);
  const usageDisplay = usePrefs((s) => s.usageDisplay);
  const showContext = usePrefs((s) => s.composerShowContext);
  const sidebarOrder = usePrefs((s) => s.sidebarOrder);
  const hideDisabled = usePrefs((s) => s.hideDisabledAgentHistory);
  const bypassMemoryScope = usePrefs((s) => s.bypassMemoryScope);
  const limitsMode: "off" | UsageDisplay = showLimits ? usageDisplay : "off";
  return (
    <section>
      <SectionTitle title={t("settings.threads")} />
      <SubTitle first>{t("settings.usageLimits")}</SubTitle>
      <Group>
        <Row label={t("settings.composerShowLimits")} hint={t("settings.composerShowLimitsHint")}>
          <Segmented<"off" | UsageDisplay>
            label={t("settings.composerShowLimits")}
            value={limitsMode}
            onChange={(value) => {
              setComposerShowLimits(value !== "off");
              if (value !== "off") setUsageDisplay(value);
            }}
            options={[
              { value: "off", label: t("settings.usageDisplay.off") },
              { value: "remaining", label: t("settings.usageDisplay.remaining") },
              { value: "used", label: t("settings.usageDisplay.used") },
            ]}
          />
        </Row>
        <Row label={t("settings.composerShowContext")}>
          <Switch checked={showContext} aria-label={t("settings.composerShowContext")} onCheckedChange={setComposerShowContext} />
        </Row>
      </Group>
      <SubTitle>{t("settings.sidebarHistory")}</SubTitle>
      <Group>
        <Row label={t("settings.sidebarOrder")}>
          <Segmented<SidebarOrder>
            value={sidebarOrder}
            onChange={setSidebarOrder}
            options={[
              { value: "projects", label: t("settings.sidebarOrder.projects") },
              { value: "quickChats", label: t("settings.sidebarOrder.quickChats") },
            ]}
          />
        </Row>
        <Row label={t("settings.activityWindow")} hint={t("settings.activityWindowHint")}>
          <ActivityWindow />
        </Row>
        <Row label={t("settings.hideDisabledHistory")} hint={t("settings.hideDisabledHistoryHint")}>
          <Switch checked={hideDisabled} aria-label={t("settings.hideDisabledHistory")} onCheckedChange={setHideDisabledAgentHistory} />
        </Row>
      </Group>
      <SubTitle>{t("settings.permissions")}</SubTitle>
      <Group>
        <Row label={t("settings.bypassMemory")} hint={t("settings.bypassMemoryHint")}>
          <Segmented<BypassMemoryScope>
            value={bypassMemoryScope}
            onChange={setBypassMemoryScope}
            options={[
              { value: "project", label: t("settings.bypassMemory.project") },
              { value: "global", label: t("settings.bypassMemory.global") },
            ]}
          />
        </Row>
      </Group>
    </section>
  );
}

function FontFamilyRow({
  label,
  hint,
  value,
  requireMonospace,
  onChange,
}: {
  label: string;
  hint: string;
  value: string;
  requireMonospace?: boolean;
  onChange: (next: string) => void;
}) {
  const t = useT();
  const labelId = useId();
  const [invalid, setInvalid] = useState(false);

  useEffect(() => {
    setInvalid(false);
  }, [value]);

  return (
    <Row
      label={label}
      labelId={labelId}
      hint={invalid ? <span className="text-warning-foreground">{t(requireMonospace ? "settings.fontInvalidMono" : "settings.fontInvalid")}</span> : hint}
    >
      <FontPicker
        labelId={labelId}
        value={value}
        defaultLabel={t("settings.fontScale.default")}
        requireMonospace={requireMonospace}
        onChange={onChange}
        onInvalidChange={setInvalid}
      />
    </Row>
  );
}

function AppearanceSection() {
  const t = useT();
  const theme = usePrefs((s) => s.theme);
  const fontStyle = usePrefs((s) => s.fontStyle);
  const chatFontSize = usePrefs((s) => s.chatFontSize);
  const activeScale = fontScaleForSize(chatFontSize);
  const [sizeDraft, setSizeDraft] = useState<string | null>(null);
  const fontSans = usePrefs((s) => s.fontSans);
  const fontMono = usePrefs((s) => s.fontMono);
  const codeWrap = usePrefs((s) => s.codeWrap);
  const chatWidth = usePrefs((s) => s.chatWidth);
  const paperGrain = usePrefs((s) => s.paperGrain);

  const parseFontSizeDraft = (raw: string): number | null => {
    const ascii = raw
      .trim()
      .replace(/[０-９]/g, (ch) => String.fromCharCode(ch.charCodeAt(0) - 0xfee0))
      .replace(/[，．,]/g, ".");
    if (!/^\d+(?:\.\d+)?$/.test(ascii)) return null;
    const parsed = Number(ascii);
    return Number.isFinite(parsed) ? parsed : null;
  };

  const commitFontSize = (raw: string) => {
    const parsed = parseFontSizeDraft(raw);
    if (parsed !== null) setChatFontSize(parsed);
    setSizeDraft(null);
  };

  return (
    <section>
      <SectionTitle title={t("settings.appearance")} />
      <Group>
        <Row label={t("settings.theme")}>
          <Segmented<ThemePref>
            value={theme}
            onChange={setTheme}
            options={[
              { value: "light", label: t("settings.themeLight"), icon: SunIcon },
              { value: "dark", label: t("settings.themeDark"), icon: MoonIcon },
              { value: "system", label: t("settings.themeSystem"), icon: MonitorIcon },
            ]}
          />
        </Row>
      </Group>
      <ThemeGallery />
      <Group className="mt-3">
        <Row label={t("settings.paperGrain")} hint={t("settings.paperGrainHint")}>
          <Switch checked={paperGrain} aria-label={t("settings.paperGrain")} onCheckedChange={setPaperGrain} />
        </Row>
      </Group>
      <SubTitle>{t("settings.readingLayout")}</SubTitle>
      <Group>
        <Row label={t("settings.fontStyle")} hint={t("settings.fontStyleHint")}>
          <Segmented<FontStyle>
            value={fontStyle}
            onChange={setFontStyle}
            options={[
              { value: "sans", label: t("settings.font.sans") },
              { value: "serif", label: t("settings.font.serif") },
              { value: "mono", label: t("settings.font.mono") },
            ]}
          />
        </Row>
        <Row label={t("settings.fontScale")}>
          <div className="flex flex-wrap items-center justify-end gap-2">
            <Segmented<FontScale>
              value={(activeScale ?? "") as FontScale}
              onChange={(scale) => {
                setSizeDraft(null);
                setFontScale(scale);
              }}
              options={[
                { value: "compact", label: t("settings.fontScale.compact") },
                { value: "default", label: t("settings.fontScale.default") },
                { value: "large", label: t("settings.fontScale.large") },
                { value: "xlarge", label: t("settings.fontScale.xlarge") },
              ]}
            />
            <div className="flex items-center gap-1.5">
              <Input
                type="text"
                inputMode="decimal"
                value={sizeDraft ?? String(chatFontSize)}
                aria-label={`${t("settings.fontScale")} (${MIN_CHAT_FONT_SIZE}–${MAX_CHAT_FONT_SIZE} px)`}
                onChange={(event) => setSizeDraft(event.currentTarget.value)}
                onBlur={(event) => commitFontSize(event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                  if (event.key === "Enter") {
                    event.preventDefault();
                    event.currentTarget.blur();
                  } else if (event.key === "ArrowUp" || event.key === "ArrowDown") {
                    event.preventDefault();
                    const parsed = sizeDraft !== null ? parseFontSizeDraft(sizeDraft) : null;
                    const start = parsed ?? chatFontSize;
                    const delta = event.key === "ArrowUp" ? 0.5 : -0.5;
                    setSizeDraft(null);
                    setChatFontSize(start + delta);
                  } else if (event.key === "Escape") {
                    event.preventDefault();
                    event.stopPropagation();
                    setSizeDraft(null);
                  }
                }}
                className="h-8 w-16 px-2 text-center text-xs tabular-nums"
              />
              <span className="text-xs text-muted-foreground">px</span>
            </div>
          </div>
        </Row>
        <Row label={t("settings.chatWidth")}>
          <Segmented<ChatWidth>
            value={chatWidth}
            onChange={setChatWidth}
            options={[
              { value: "standard", label: t("settings.chatWidth.standard") },
              { value: "wide", label: t("settings.chatWidth.wide") },
              { value: "full", label: t("settings.chatWidth.full") },
            ]}
          />
        </Row>
      </Group>
      <SubTitle>{t("settings.typographyCode")}</SubTitle>
      <Group>
        <FontFamilyRow
          label={t("settings.interfaceFont")}
          hint={t("settings.interfaceFontHint")}
          value={fontSans}
          onChange={setFontSans}
        />
        <FontFamilyRow
          label={t("settings.codeFont")}
          hint={t("settings.codeFontHint")}
          value={fontMono}
          requireMonospace
          onChange={setFontMono}
        />
        <Row label={t("settings.codeWrap")} hint={t("settings.codeWrapHint")}>
          <Switch checked={codeWrap} aria-label={t("settings.codeWrap")} onCheckedChange={setCodeWrap} />
        </Row>
      </Group>
    </section>
  );
}

function KeyboardSection() {
  const t = useT();
  const sendKey = usePrefs((s) => s.sendKey);
  const changed = usePrefs((s) => Object.keys(s.keybindings).length > 0);
  const desktop = useDesktopChrome().chrome !== "web";
  const mod = isMac ? "⌘" : "Ctrl";
  const sendLabel = (key: SendKey) => t(`settings.sendKey.${key}`, { mod });
  return (
    <section>
      <SectionTitle
        title={t("settings.keyboard")}
        action={
          changed ? (
            <Button size="sm" variant="outline" onClick={resetKeybindings}>
              <RotateCcwIcon />
              {t("settings.shortcutsResetAll")}
            </Button>
          ) : undefined
        }
      />
      <Group>
        <Row label={t("settings.sendKey")} hint={t("settings.sendKeyHint")}>
          <Menu>
            <MenuTrigger render={<Button size="sm" variant="outline" className="max-w-64 min-w-40 justify-between" />}>
              <span className="truncate">{sendLabel(sendKey)}</span>
              <ChevronDownIcon className="size-3.5 shrink-0 opacity-70" />
            </MenuTrigger>
            <MenuPopup align="end" className="w-72">
              <MenuRadioGroup value={sendKey} onValueChange={(next) => setSendKey(next as SendKey)}>
                {SEND_KEYS.map((key) => (
                  <MenuRadioItem key={key} value={key}>
                    {sendLabel(key)}
                  </MenuRadioItem>
                ))}
              </MenuRadioGroup>
            </MenuPopup>
          </Menu>
        </Row>
      </Group>
      <SubTitle>{t("settings.shortcuts")}</SubTitle>
      <p className="-mt-1 mb-2 text-xs text-muted-foreground">{t("settings.shortcutsHint")}</p>
      <Group>
        {COMMANDS.map((command) => (
          <ShortcutRow key={command.id} id={command.id} label={t(command.label)} />
        ))}
      </Group>
      <SubTitle>{t("settings.shortcutsFixed")}</SubTitle>
      <Group>
        <Row label={t("keys.answer")}>
          <Kbd>1–9</Kbd>
        </Row>
        <Row label={t("keys.jumpActive")}>
          <Kbd>{isMac ? "⌥1–9" : "Alt+1–9"}</Kbd>
        </Row>
        {desktop ? (
          <Row label={t("keys.zoom")}>
            <Kbd>{isMac ? "⌘=  ⌘−  ⌘0" : "Ctrl+=  Ctrl+−  Ctrl+0"}</Kbd>
          </Row>
        ) : null}
      </Group>
    </section>
  );
}

function ShortcutRow({ id, label }: { id: CommandId; label: string }) {
  const t = useT();
  const current = useBinding(id);
  const [recording, setRecording] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const apply = useCallback(
    (shortcut: string) => {
      const found = bindingProblem(id, shortcut);
      if (found) {
        setProblem(
          found.kind === "modifier"
            ? t("settings.shortcutNeedsModifier", { mod: isMac ? "⌘" : "Ctrl" })
            : t("settings.shortcutConflict", { command: t(found.by) }),
        );
        return false;
      }
      setKeybinding(id, shortcut === defaultBinding(id) ? null : shortcut);
      setProblem(null);
      return true;
    },
    [id, t],
  );
  useEffect(() => {
    if (!recording) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing) return;
      event.preventDefault();
      event.stopPropagation();
      const plain = !event.ctrlKey && !event.metaKey && !event.altKey && !event.shiftKey;
      if (plain && event.key === "Escape" && id !== "stop") {
        setRecording(false);
        return;
      }
      if (plain && (event.key === "Backspace" || event.key === "Delete")) {
        setKeybinding(id, "");
        setRecording(false);
        setProblem(null);
        return;
      }
      const shortcut = shortcutFromEvent(event);
      if (!shortcut) return;
      if (apply(shortcut)) setRecording(false);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [recording, id, apply]);
  const isDefault = current === defaultBinding(id);
  const hint = problem ?? (id === "stop" && isBareShortcut(current) ? t("keys.stopHint") : undefined);
  return (
    <Row label={label} hint={hint ? <span className={problem ? "text-destructive-foreground" : undefined}>{hint}</span> : undefined}>
      <div className="flex items-center gap-1">
        {!isDefault ? (
          <Tip label={t("settings.shortcutReset")}>
            <Button
              size="icon-xs"
              variant="ghost-muted"
              aria-label={t("settings.shortcutReset")}
              onClick={() => apply(defaultBinding(id))}
            >
              <RotateCcwIcon />
            </Button>
          </Tip>
        ) : null}
        <Button
          size="sm"
          variant="outline"
          aria-pressed={recording}
          aria-label={`${label}: ${current ? formatShortcut(current) : t("settings.shortcutOff")}`}
          className={cn("min-w-28 justify-center tabular-nums", recording && "border-primary text-primary", !current && "text-muted-foreground")}
          onClick={() => {
            setProblem(null);
            setRecording((value) => !value);
          }}
          onBlur={() => setRecording(false)}
        >
          {recording ? t("settings.shortcutRecord") : current ? formatShortcut(current) : t("settings.shortcutOff")}
        </Button>
      </div>
    </Row>
  );
}

const PUSH_BLOCKER_HINTS = {
  "needs-https": "settings.pushNeedsHttps",
  "install-first": "settings.pushInstallFirst",
  unsupported: "settings.pushUnsupported",
  blocked: "settings.pushBlocked",
} as const;

/** The one notification choice a paired device makes for itself: push to this browser. */
function DevicePush() {
  const t = useT();
  const lang = useLang();
  const [status, setStatus] = useState<PushStatus | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    client()
      .request("push.status", {})
      .then(setStatus)
      .catch(() => setStatus(null));
  }, []);
  const blocker = pushBlocker(status);
  const subscribed = !!status?.subscribed;
  const toggle = async (on: boolean) => {
    if (!status) return;
    setBusy(true);
    try {
      setStatus(on ? await enablePush(status, lang) : await disablePush());
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Group>
      <Row label={t("settings.pushDevice")} hint={t(blocker && !subscribed ? PUSH_BLOCKER_HINTS[blocker] : "settings.pushHint")}>
        <Switch
          checked={subscribed}
          disabled={busy || !status || (!!blocker && !subscribed)}
          aria-label={t("settings.pushDevice")}
          onCheckedChange={(on) => void toggle(on)}
        />
      </Row>
    </Group>
  );
}

function NotificationsSection() {
  const t = useT();
  const { settings, update } = useSettings();
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const notif = resolvedNotificationSettings(settings);
  const disabled = remoteClient || !settings;
  const alertsOff = notif.mode === "off";
  const modes: NotificationMode[] = ["off", "notifications", "sound", "notifications_and_sound"];
  const modeLabel = (mode: NotificationMode) => t(`settings.notificationsMode.${mode}`);
  const patchNotif = (patch: Partial<NotificationSettings>) => void update({ notifications: patch });
  const testAlert = () => {
    unlockNotificationAudio();
    if (alertsOff) {
      toast.info(t("settings.notificationsTestOff"));
      return;
    }
    if (hasSound(notif.mode)) void playNotificationChime("complete");
    if (hasPopup(notif.mode)) {
      if (!remoteClient) {
        void client()
          .request("app.notify", {
            title: t("app.name"),
            body: t("settings.notificationsTestBody"),
          })
          .catch((error) => toast.error(errorMessage(error)));
      } else {
        toast.info(t("settings.notificationsTestHost"));
      }
    } else if (notif.mode === "sound") {
      toast.success(t("settings.notificationsTestSound"));
    }
  };
  return (
    <section>
      <SectionTitle
        title={t("settings.notifications")}
        action={
          <Button size="sm" variant="outline" onClick={testAlert}>
            <BellIcon />
            {t("settings.notificationsTest")}
          </Button>
        }
      />
      {remoteClient ? (
        <>
          <DevicePush />
          <p className="mt-4 mb-2 text-xs text-muted-foreground">{t("settings.hostOnly")}</p>
        </>
      ) : null}
      <Group>
        <Row label={t("settings.notificationsMode")} hint={t("settings.notificationsHint")}>
          <Menu>
            <MenuTrigger disabled={disabled} render={<Button size="sm" variant="outline" className="min-w-40 justify-between" />}>
              <span className="truncate">{modeLabel(notif.mode)}</span>
              <ChevronDownIcon className="size-3.5 opacity-70" />
            </MenuTrigger>
            <MenuPopup align="end" className="w-48">
              <MenuRadioGroup
                value={notif.mode}
                onValueChange={(next) => {
                  const mode = next as NotificationMode;
                  if (hasSound(mode)) unlockNotificationAudio();
                  patchNotif({ mode });
                }}
              >
                {modes.map((mode) => (
                  <MenuRadioItem key={mode} value={mode}>
                    {modeLabel(mode)}
                  </MenuRadioItem>
                ))}
              </MenuRadioGroup>
            </MenuPopup>
          </Menu>
        </Row>
        {!alertsOff ? (
          <Row label={t("settings.notificationsBackgroundOnly")} hint={t("settings.notificationsBackgroundOnlyHint")}>
            <Switch
              checked={notif.backgroundOnly}
              disabled={disabled}
              aria-label={t("settings.notificationsBackgroundOnly")}
              onCheckedChange={(backgroundOnly) => patchNotif({ backgroundOnly })}
            />
          </Row>
        ) : null}
      </Group>
      {!alertsOff ? (
        <>
          <SubTitle>{t("settings.notificationsEvents")}</SubTitle>
          <Group>
            <Row label={t("settings.notificationsOnComplete")}>
              <Switch
                checked={notif.onComplete}
                disabled={disabled}
                aria-label={t("settings.notificationsOnComplete")}
                onCheckedChange={(onComplete) => patchNotif({ onComplete })}
              />
            </Row>
            <Row label={t("settings.notificationsOnInput")}>
              <Switch
                checked={notif.onInput}
                disabled={disabled}
                aria-label={t("settings.notificationsOnInput")}
                onCheckedChange={(onInput) => patchNotif({ onInput })}
              />
            </Row>
            <Row label={t("settings.notificationsOnError")}>
              <Switch
                checked={notif.onError}
                disabled={disabled}
                aria-label={t("settings.notificationsOnError")}
                onCheckedChange={(onError) => patchNotif({ onError })}
              />
            </Row>
          </Group>
        </>
      ) : null}
      <SubTitle>{t("settings.notificationsBadgeGroup")}</SubTitle>
      <Group>
        <Row label={t("settings.notificationsBadge")} hint={t("settings.notificationsBadgeHint")}>
          <Switch
            checked={notif.badgeEnabled}
            disabled={disabled}
            aria-label={t("settings.notificationsBadge")}
            onCheckedChange={(badgeEnabled) => patchNotif({ badgeEnabled })}
          />
        </Row>
        {notif.badgeEnabled ? (
          <>
            <Row label={t("settings.notificationsBadgeScope")}>
              <Segmented<BadgeScope>
                value={notif.badgeScope}
                disabled={disabled}
                onChange={(badgeScope) => patchNotif({ badgeScope })}
                options={[
                  { value: "attention", label: t("settings.notificationsBadgeScope.attention") },
                  { value: "needs_input", label: t("settings.notificationsBadgeScope.needs_input") },
                ]}
              />
            </Row>
            <Row label={t("settings.notificationsBadgeClear")}>
              <Segmented<BadgeClearMode>
                value={notif.badgeClear}
                disabled={disabled}
                onChange={(badgeClear) => patchNotif({ badgeClear })}
                options={[
                  { value: "on_thread_open", label: t("settings.notificationsBadgeClear.on_thread_open") },
                  { value: "on_window_focus", label: t("settings.notificationsBadgeClear.on_window_focus") },
                ]}
              />
            </Row>
          </>
        ) : null}
      </Group>
    </section>
  );
}

function StorageSection() {
  const t = useT();
  const remoteClient = useStore((s) => s.app?.remoteClient ?? false);
  const local = useIsLocalDesktop();
  const progress = useStore((s) => s.voiceProgress);
  const status = useStore((s) => s.storage);
  const [error, setError] = useState<string | null>(null);
  const [changing, setChanging] = useState<StorageKind | null>(null);
  const [browsing, setBrowsing] = useState<StorageKind | null>(null);

  const refresh = () => {
    setError(null);
    actions.refreshStorage().catch((failure) => setError(errorMessage(failure)));
  };
  const connection = useStore((s) => s.connection);
  useEffect(() => {
    if (connection === "open") refresh();
  }, [connection]);

  const apply = async (kind: StorageKind, path: string | null) => {
    setChanging(kind);
    try {
      actions.setStorage(await client().request("storage.set", path ? { kind, path } : { kind }));
      if (kind === "voice") void actions.refreshVoice();
    } catch (failure) {
      toast.error(failure instanceof RpcFailure && failure.code === "bad_request" ? t("storage.unusable") : errorMessage(failure));
    } finally {
      setChanging(null);
    }
  };

  const change = async (kind: StorageKind, current: string) => {
    if (!canPickSystemFolder()) {
      setBrowsing(kind);
      return;
    }
    const path = await pickSystemFolder(current);
    if (path) await apply(kind, path);
  };

  if (!status) return error ? (
    <div className="flex items-center justify-between gap-3">
      <p role="alert" className="text-sm text-destructive-foreground">{error}</p>
      <Button size="sm" variant="outline" onClick={refresh}>{t("common.retry")}</Button>
    </div>
  ) : <Spinner className="mx-auto my-10 block text-muted-foreground" />;

  const moving = progress?.stage === "moving" && !progress.done;
  const movedPercent = moving && progress.totalBytes > 0 ? Math.min(100, Math.round((progress.downloadedBytes / progress.totalBytes) * 100)) : 0;
  const locked = remoteClient || changing !== null || moving;
  const chosen = (kind: StorageKind, folder: StorageStatus["voice"]) => ({
    busy: changing === kind || (kind === "voice" && moving),
    disabled: locked,
    onChange: () => void change(kind, folder.path),
    onReset: folder.custom ? () => void apply(kind, null) : undefined,
  });
  return (
    <section>
      <SectionTitle title={t("settings.storage")} />
      {remoteClient ? <p className="mb-3 text-xs text-muted-foreground">{t("settings.hostOnly")}</p> : null}
      <Group>
        <StorageRow label={t("storage.quickChats")} note={t("storage.quickChatsHint")} folder={status.quickChats} open={local} {...chosen("quick_chats", status.quickChats)} />
        {status.earlierQuickChats
          .filter((folder) => folder.bytes > 0)
          .map((folder) => (
            <StorageRow key={folder.path} label={t("storage.earlierQuickChats")} folder={folder} open={local} />
          ))}
        <StorageRow label={t("storage.voice")} note={t("storage.voiceHint")} folder={status.voice} open={local} {...chosen("voice", status.voice)} />
        {moving ? (
          <div className="flex flex-col gap-1.5 px-4 py-3">
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
              <div className="h-full bg-primary transition-[width]" style={{ width: `${movedPercent}%` }} />
            </div>
            <div className="flex items-center justify-between text-xs tabular-nums text-muted-foreground">
              <span>{t("voice.moving")}</span>
              <span>{`${formatBytes(progress.downloadedBytes)} / ${formatBytes(progress.totalBytes)}`}</span>
            </div>
          </div>
        ) : null}
        <StorageRow label={t("storage.data")} note={t("storage.dataHint")} folder={status.data} open={local} />
      </Group>
      <FolderBrowser
        open={browsing !== null}
        onOpenChange={(open) => !open && setBrowsing(null)}
        onChoose={(path) => {
          if (browsing) void apply(browsing, path);
          setBrowsing(null);
        }}
      />
    </section>
  );
}

function StorageRow({
  label,
  note,
  folder,
  open,
  busy,
  disabled,
  onChange,
  onReset,
}: {
  label: string;
  note?: string;
  folder: StorageStatus["data"];
  open: boolean;
  busy?: boolean;
  disabled?: boolean;
  onChange?: () => void;
  onReset?: () => void;
}) {
  const t = useT();
  const path = displayPath(folder.path);
  return (
    <Row
      label={label}
      hint={
        <>
          <span className="block [overflow-wrap:anywhere]">
            <span className="font-mono">{path}</span>
            <span className="tabular-nums"> · {formatBytes(folder.bytes)}</span>
          </span>
          {note ? <span className="mt-0.5 block">{note}</span> : null}
        </>
      }
    >
      {open && folder.bytes > 0 ? (
        <Tip label={t("open.folder")}>
          <Button size="icon-sm" variant="ghost-muted" aria-label={t("open.folder")} onClick={() => void actions.openExternal(folder.path, "folder")}>
            <FolderOpenIcon />
          </Button>
        </Tip>
      ) : null}
      {onReset ? (
        <Tip label={t("storage.useDefault")}>
          <Button size="icon-sm" variant="ghost-muted" aria-label={t("storage.useDefault")} disabled={disabled} onClick={onReset}>
            <RotateCcwIcon />
          </Button>
        </Tip>
      ) : null}
      {onChange ? (
        <Button size="sm" variant="outline" disabled={disabled} onClick={onChange}>
          {busy ? <Spinner className="size-3.5" /> : null}
          {t("storage.change")}
        </Button>
      ) : null}
    </Row>
  );
}

function AboutSection() {
  const t = useT();
  const app = useStore((s) => s.app);

  return (
    <section>
      <SectionTitle title={t("settings.about")} />
      <Group>
        <Row label={t("settings.version")}>
          <span className="font-mono text-xs text-muted-foreground">{app?.version}</span>
        </Row>
        <Row label={t("settings.host")}>
          <span className="font-mono text-xs text-muted-foreground">
            {app?.hostname} · {app?.platform}
          </span>
        </Row>
        <Row label={t("settings.protocol")}>
          <span className="font-mono text-xs text-muted-foreground">v{app?.protocolVersion}</span>
        </Row>
      </Group>
    </section>
  );
}
