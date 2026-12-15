use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

use serde_json::Value;
use tokio::sync::{broadcast, watch, Mutex, Notify};
use verre_agent_api::{AgentError, Result, SessionRecord};
use verre_proto::{rpc::*, *};

use crate::{
    bad_request, files, flags,
    home::{AgentState, Home},
    internal, not_found, now, page_limit, rate_limits,
    registry::Registry,
    sessions::Sessions,
    storage::{Filter, Index, SearchScope},
    voice::VoiceManager,
    workspace,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowTheme {
    pub theme: Option<String>,
    pub background: Option<String>,
}

pub struct Core {
    registry: RwLock<Arc<Registry>>,
    pub(crate) registry_changed: watch::Sender<()>,
    theme: watch::Sender<WindowTheme>,
    badge: watch::Sender<u32>,
    language: watch::Sender<Option<String>>,
    notify_tx: broadcast::Sender<NotifyParams>,
    pub(crate) store: Arc<Index>,
    pub(crate) sessions: Sessions,
    pub(crate) history_edits: tokio::sync::RwLock<()>,
    pub(crate) events: broadcast::Sender<Arc<ServerEvent>>,
    detection: RwLock<Detection>,
    detection_refresh: Mutex<()>,
    pub(crate) history_requested: Notify,
    /// Bumped when the user asks for fresh history; watchers then also ask the agents themselves.
    pub(crate) history_epoch: AtomicU64,
    pub(crate) presence: crate::presence::Presence,
    pub(crate) push: crate::push::PushState,
    pub(crate) project_refresh_requested: AtomicBool,
    shutting_down: AtomicBool,
    voice: VoiceManager,
    storage_change: Mutex<()>,
    pub(crate) idle_options: std::sync::Mutex<crate::sessions::IdleOptionReads>,
    agent_config_epochs: std::sync::Mutex<HashMap<String, u64>>,
    pub home: Home,
}

#[derive(Default)]
struct Detection {
    agents: Option<Vec<AgentInfo>>,
    pending_rate_limits: BTreeSet<String>,
    external_rate_limits: rate_limits::Feed,
}

impl Core {
    pub fn new(home: Home, registry: Registry) -> Arc<Self> {
        let store = Index::open(home.root()).unwrap_or_else(|error| {
            home.log(&format!("Index unavailable: {error}"));
            Index::temporary()
        });
        let local_prefs = home.prefs("local");
        let theme = watch::channel(window_theme(&local_prefs)).0;
        let language = watch::channel(window_language(&local_prefs)).0;
        let badge = watch::channel(0).0;
        match store.created_in_verre() {
            Ok(ids) if !ids.is_empty() => {
                if let Err(error) = home.change_state(|state| {
                    for id in ids {
                        state.threads.entry(id).or_default().created_here = true;
                    }
                }) {
                    home.log(&format!("Could not keep Verre session origins: {error}"));
                }
            }
            Ok(_) => {}
            Err(error) => home.log(&format!("Could not read Verre session origins: {error}")),
        }
        if let Err(error) = crate::locations::settle_voice_move(&home) {
            home.log(&format!(
                "Could not settle the last voice folder move: {error}"
            ));
        }
        if let Ok(voice_root) = home.voice_root() {
            if voice_root.is_dir() {
                crate::voice::cleanup_stale_temp(&voice_root, Some(Duration::from_secs(1800)));
            }
        }
        let external_rate_limits = rate_limits::load(home.root()).unwrap_or_default();
        Arc::new(Self {
            home,
            registry: RwLock::new(Arc::new(registry)),
            registry_changed: watch::channel(()).0,
            theme,
            badge,
            language,
            notify_tx: broadcast::channel(64).0,
            store: Arc::new(store),
            sessions: Sessions::default(),
            history_edits: tokio::sync::RwLock::default(),
            events: broadcast::channel(1024).0,
            detection: RwLock::new(Detection {
                external_rate_limits,
                ..Detection::default()
            }),
            detection_refresh: Mutex::new(()),
            history_requested: Notify::new(),
            history_epoch: AtomicU64::new(0),
            presence: crate::presence::Presence::default(),
            push: crate::push::PushState::default(),
            project_refresh_requested: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            voice: VoiceManager::default(),
            storage_change: Mutex::new(()),
            idle_options: Default::default(),
            agent_config_epochs: Default::default(),
        })
    }

    pub(crate) fn agent_config_epoch(&self, agent_id: &str) -> u64 {
        self.agent_config_epochs
            .lock()
            .unwrap()
            .get(agent_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn theme_watch(&self) -> watch::Receiver<WindowTheme> {
        self.theme.subscribe()
    }

    pub fn badge_watch(&self) -> watch::Receiver<u32> {
        self.badge.subscribe()
    }

    pub fn language_watch(&self) -> watch::Receiver<Option<String>> {
        self.language.subscribe()
    }

    pub fn notify_subscribe(&self) -> broadcast::Receiver<NotifyParams> {
        self.notify_tx.subscribe()
    }

    pub fn emit_navigate(&self, thread_id: String) {
        self.publish(ServerEvent::AppNavigate { thread_id });
    }

    pub(crate) fn set_badge(&self, count: u32) {
        self.badge.send_if_modified(|current| {
            if *current == count {
                return false;
            }
            *current = count;
            true
        });
    }

    pub(crate) fn notify(&self, params: NotifyParams) {
        let settings = self.home.settings();
        if settings.notifications_enabled
            && matches!(
                settings.notifications.mode,
                NotificationMode::Notifications | NotificationMode::NotificationsAndSound
            )
        {
            let _ = self.notify_tx.send(params);
        }
    }

    pub(crate) async fn git_status(&self, cwd: &Path, remote: bool) -> Result<GitStatusResult> {
        if !remote {
            return workspace::git_status(cwd).await;
        }
        match self.remote_repository(cwd).await? {
            Some(repo) => repo.status().await,
            None => Ok(GitStatusResult::default()),
        }
    }

    pub(crate) async fn git_diff(
        &self,
        cwd: &Path,
        path: &str,
        remote: bool,
    ) -> Result<GitDiffResult> {
        if !remote {
            return workspace::git_diff(cwd, path).await;
        }
        self.remote_repository(cwd)
            .await?
            .ok_or_else(|| bad_request("Workspace is not inside a Git work tree"))?
            .diff(path)
            .await
    }

    pub(crate) async fn worktrees(&self, cwd: &Path, remote: bool) -> Result<WorktreesResult> {
        let Some(repo) = workspace::Repository::discover_worktrees(cwd).await? else {
            return Ok(WorktreesResult::default());
        };
        if remote {
            check_project_path(repo.root(), &self.projects()?)?;
        }
        repo.worktrees().await
    }

    pub async fn create_worktree(
        &self,
        params: WorktreeCreateParams,
    ) -> Result<WorktreeCreateResult> {
        let (path, branch) =
            workspace::create_worktree(Path::new(params.cwd.trim()), &params.title).await?;
        Ok(WorktreeCreateResult {
            path: path.to_string_lossy().into_owned(),
            branch,
        })
    }

    pub async fn check_worktree_removal(
        &self,
        params: WorktreePathParams,
    ) -> Result<WorktreeRemovalCheck> {
        workspace::check_worktree_removal(
            Path::new(params.path.trim()),
            self.home.user_home(),
            self.home.root(),
            &|folder| self.sessions.live_cwd_inside(folder),
        )
        .await
    }

    pub async fn remove_worktree(
        &self,
        params: WorktreeRemoveParams,
    ) -> Result<WorktreeRemoveResult> {
        workspace::remove_worktree(
            Path::new(params.path.trim()),
            params.confirmed_changed_files,
            self.home.user_home(),
            self.home.root(),
            &|folder| self.sessions.live_cwd_inside(folder),
        )
        .await
    }

    pub(crate) async fn read_workspace_file(
        &self,
        params: WorkspaceFileParams,
        remote: bool,
    ) -> Result<WorkspaceFileResult> {
        let projects = remote.then(|| self.projects()).transpose()?;
        tokio::task::spawn_blocking(move || {
            let raw_cwd = params.cwd.trim();
            let cwd = if let Some(projects) = projects {
                Some(project_directory(Path::new(raw_cwd), &projects)?)
            } else if raw_cwd.is_empty() {
                None
            } else {
                Some(files::directory(Path::new(raw_cwd))?)
            };
            workspace::read_file(
                cwd.as_deref(),
                &params.path,
                remote || params.workspace_only == Some(true),
            )
        })
        .await
        .map_err(internal)?
    }

    pub(crate) async fn open_workspace_pdf(
        &self,
        params: WorkspaceFileParams,
        remote: bool,
    ) -> Result<(std::fs::File, u64, String)> {
        let projects = remote.then(|| self.projects()).transpose()?;
        tokio::task::spawn_blocking(move || {
            let raw_cwd = params.cwd.trim();
            let cwd = if let Some(projects) = projects {
                Some(project_directory(Path::new(raw_cwd), &projects)?)
            } else if raw_cwd.is_empty() {
                None
            } else {
                Some(files::directory(Path::new(raw_cwd))?)
            };
            workspace::open_pdf(cwd.as_deref(), &params.path, remote)
        })
        .await
        .map_err(internal)?
    }

    pub(crate) async fn rollback_thread(
        self: &Arc<Self>,
        params: ThreadRollbackParams,
    ) -> Result<(ThreadOpenResult, Arc<crate::sessions::Thread>)> {
        if params.before_turn_id.trim().is_empty() {
            return Err(bad_request("Rollback requires a turn ID"));
        }
        let core = self.clone();
        tokio::spawn(async move {
            let thread = core.thread(&params.thread_id).await?;
            let snapshot = thread.rollback(&params).await?;
            Ok((snapshot, thread))
        })
        .await
        .map_err(internal)?
    }

    pub(crate) async fn side_question(
        self: &Arc<Self>,
        params: ThreadSideQuestionParams,
    ) -> Result<ThreadSideQuestionResult> {
        if params.question.trim().is_empty() {
            return Err(bad_request("Side question is empty"));
        }
        let answer = self
            .thread(&params.thread_id)
            .await?
            .side_question(&params.question)
            .await?;
        Ok(ThreadSideQuestionResult { answer })
    }

    pub(crate) async fn rewind_thread_files(
        self: &Arc<Self>,
        params: ThreadRewindFilesParams,
    ) -> Result<RewindFilesResult> {
        let core = self.clone();
        tokio::spawn(async move {
            core.thread(&params.thread_id)
                .await?
                .rewind_files(&params.user_message_id, params.dry_run)
                .await
        })
        .await
        .map_err(internal)?
    }

    async fn remote_repository(&self, cwd: &Path) -> Result<Option<workspace::Repository>> {
        let repo = workspace::Repository::discover(cwd).await?;
        if let Some(repo) = &repo {
            check_project_path(repo.root(), &self.projects()?)?;
        }
        Ok(repo)
    }

    pub(crate) async fn open_external(&self, params: OpenExternalParams) -> Result<()> {
        let editor = self.home.settings().external_editor;
        tokio::task::spawn_blocking(move || workspace::open_external(params, editor.as_deref()))
            .await
            .map_err(internal)?
    }

    pub(crate) fn prefs_set(&self, device_id: &str, prefs: Value) -> Result<()> {
        self.home.change_state(|state| {
            state.prefs.insert(device_id.into(), prefs);
        })?;
        if device_id == "local" {
            self.home.read_state(|state| {
                let local = &state.prefs["local"];
                let theme = window_theme(local);
                self.theme.send_if_modified(|current| {
                    if *current == theme {
                        return false;
                    }
                    *current = theme;
                    true
                });
                let language = window_language(local);
                self.language.send_if_modified(|current| {
                    if *current == language {
                        return false;
                    }
                    *current = language;
                    true
                });
            });
        }
        Ok(())
    }

    pub(crate) fn request_history_refresh(&self) {
        self.history_epoch.fetch_add(1, Ordering::AcqRel);
        self.history_requested.notify_waiters();
    }

    pub fn registry(&self) -> Arc<Registry> {
        self.registry.read().unwrap().clone()
    }

    pub(crate) async fn session_worker(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let minutes = self.home.settings().idle_release_minutes;
            let idle = (minutes != 0).then(|| Duration::from_secs(u64::from(minutes) * 60));
            self.sessions.maintenance(idle).await;
            self.registry()
                .release_idle(|id| self.sessions.has_live(id), idle)
                .await;
            self.voice.evict_idle(Duration::from_secs(300)).await;
            self.log_native_drift();
        }
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let mut tasks = tokio::task::JoinSet::new();
        for thread in self.sessions.snapshot() {
            tasks.spawn(async move { thread.shutdown().await });
        }
        while tasks.join_next().await.is_some() {}
        self.voice.unload().await;
        self.registry().shutdown().await;
        self.log_native_drift();
    }

    pub(crate) fn log_native_drift(&self) {
        for message in verre_agent_api::drift::drain() {
            self.home.log(&message);
        }
    }

    pub(crate) fn broadcast(&self, event: Arc<ServerEvent>) {
        let _ = self.events.send(event);
    }

    pub(crate) fn publish(&self, event: ServerEvent) {
        self.broadcast(Arc::new(event));
    }

    pub fn app_info(&self, remote_client: bool) -> AppInfo {
        AppInfo {
            version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: PROTOCOL_VERSION,
            platform: std::env::consts::OS.into(),
            hostname: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "localhost".into()),
            home_dir: self.home.user_home().to_string_lossy().into_owned(),
            data_dir: files::normalize(self.home.root())
                .to_string_lossy()
                .into_owned(),
            quick_chat_dirs: self
                .home
                .quick_chat_dirs()
                .iter()
                .map(|dir| dir.to_string_lossy().into_owned())
                .collect(),
            remote_client,
            dev_flags: flags::enabled_ids(),
        }
    }

    pub(crate) fn check_agent_enabled(&self, id: &str) -> Result<()> {
        if self
            .home
            .settings()
            .agents
            .get(id)
            .is_some_and(|config| !config.enabled)
        {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Agent is disabled: {id}"),
            ));
        }
        Ok(())
    }

    pub async fn agents(&self, refresh: bool) -> Vec<AgentInfo> {
        if !refresh {
            if let Some(agents) = self.detection.read().unwrap().agents.as_ref() {
                return self.current_auth(agents.clone());
            }
        }
        let guard = self.detection_refresh.lock().await;
        self.agents_with_lock(refresh, guard).await
    }

    async fn agents_with_lock(
        &self,
        refresh: bool,
        _lock: tokio::sync::MutexGuard<'_, ()>,
    ) -> Vec<AgentInfo> {
        if !refresh {
            if let Some(agents) = self.detection.read().unwrap().agents.as_ref() {
                return self.current_auth(agents.clone());
            }
        } else {
            let settings = self.home.settings();
            if let Ok(Some((next, retired))) = self.registry().refresh_missing(&settings) {
                retired.retire();
                *self.registry.write().unwrap() = Arc::new(next);
                self.registry_changed.send_replace(());
                tokio::spawn(async move { retired.shutdown().await });
            }
        }
        let previous = self
            .detection
            .read()
            .unwrap()
            .agents
            .clone()
            .unwrap_or_default();
        let mut tasks = tokio::task::JoinSet::new();
        let mut disabled_agents = Vec::new();
        let mut disabled_ids = BTreeSet::new();
        let mut seed_map: BTreeMap<String, AgentInfo> = BTreeMap::new();
        let registry = self.registry();
        for agent in registry.all() {
            if self.check_agent_enabled(agent.id()).is_err() {
                let info = previous
                    .iter()
                    .find(|info| info.id == agent.id())
                    .cloned()
                    .or_else(|| agent.snapshot())
                    .unwrap_or_else(|| crate::registry::disabled_info(agent.id()));
                let entry = AgentInfo {
                    error: info.error.filter(|msg| msg != "Disabled in settings"),
                    rate_limits: Vec::new(),
                    rate_limits_updated_at: None,
                    rate_limits_source: None,
                    rate_limits_external: false,
                    ..info
                };
                disabled_ids.insert(entry.id.clone());
                seed_map.insert(entry.id.clone(), entry.clone());
                disabled_agents.push(entry);
                continue;
            }
            if let Some(snapshot) = previous
                .iter()
                .find(|info| info.id == agent.id())
                .cloned()
                .or_else(|| agent.snapshot())
            {
                seed_map.insert(snapshot.id.clone(), snapshot);
            }
            let agent = agent.clone();
            let Ok(guard) = registry.enter(agent.id(), true).await else {
                continue;
            };
            tasks.spawn(async move {
                let _guard = guard;
                agent.info().await
            });
        }
        let stream_progress = !refresh
            && previous.is_empty()
            && tasks.len() > 1
            && seed_map.values().any(|info| info.installed);
        if stream_progress {
            let mut seeded: Vec<_> = seed_map.values().cloned().collect();
            for info in &mut seeded {
                if !disabled_ids.contains(&info.id) {
                    self.merge_agent_rate_limits(info);
                }
            }
            let seeded = self.current_auth(seeded);
            self.publish(ServerEvent::AgentsUpdated { agents: seeded });
        }
        let mut agents = disabled_agents;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(info) => {
                    if stream_progress && !tasks.is_empty() && info.installed {
                        seed_map.insert(info.id.clone(), info.clone());
                        let mut partial: Vec<_> = seed_map.values().cloned().collect();
                        for entry in &mut partial {
                            if !disabled_ids.contains(&entry.id) {
                                self.merge_agent_rate_limits(entry);
                            }
                        }
                        let partial = self.current_auth(partial);
                        self.publish(ServerEvent::AgentsUpdated { agents: partial });
                    }
                    agents.push(info);
                }
                Err(error) => self.home.log(&format!("Agent detection failed: {error}")),
            }
        }
        agents.sort_by(|left, right| left.id.cmp(&right.id));
        let mut agents = self.current_auth(agents);
        let mut detection = self.detection.write().unwrap();
        for info in &mut agents {
            let disabled = disabled_ids.contains(&info.id);
            if !disabled {
                self.apply_agent_rate_limits(info, &detection.external_rate_limits);
            }
            if detection.pending_rate_limits.remove(&info.id) {
                self.publish(ServerEvent::AgentChanged {
                    agent: info.clone(),
                });
            }
        }
        detection.agents = Some(agents.clone());
        self.publish(ServerEvent::AgentsUpdated {
            agents: agents.clone(),
        });
        agents
    }

    fn merge_agent_rate_limits(&self, info: &mut AgentInfo) {
        // Exclusive so the compare-and-save of the native snapshot cannot interleave.
        #[allow(clippy::readonly_write_lock)]
        let detection = self.detection.write().unwrap();
        self.apply_agent_rate_limits(info, &detection.external_rate_limits);
    }

    fn apply_agent_rate_limits(&self, info: &mut AgentInfo, external: &rate_limits::Feed) {
        let cached = self
            .home
            .read_state(|state| state.agents.get(&info.id).cloned())
            .unwrap_or_default();
        let observed_at = info.rate_limits_updated_at.unwrap_or_else(now);
        let (native_limits, native_updated_at) = if !info.rate_limits.is_empty()
            && !info.rate_limits_external
            && info.rate_limits_source.is_none()
            && Some(observed_at) >= cached.rate_limits_updated_at
            && self.save_agent_rate_limits(&info.id, &info.rate_limits, observed_at)
        {
            (std::mem::take(&mut info.rate_limits), Some(observed_at))
        } else {
            (cached.rate_limits, cached.rate_limits_updated_at)
        };
        rate_limits::resolve(
            info,
            native_limits,
            native_updated_at,
            external.get(&info.id),
        );
    }

    pub(crate) fn reload_external_rate_limits(&self, next: rate_limits::Feed) {
        let mut detection = self.detection.write().unwrap();
        if detection.external_rate_limits == next {
            return;
        }
        detection.external_rate_limits = next;
        let detection = &mut *detection;
        let Some(agents) = detection.agents.as_mut() else {
            return;
        };
        let mut changed = false;
        for agent in agents.iter_mut() {
            if self.check_agent_enabled(&agent.id).is_err() {
                continue;
            }
            let before = agent.clone();
            agent.rate_limits.clear();
            agent.rate_limits_updated_at = None;
            agent.rate_limits_source = None;
            agent.rate_limits_external = false;
            self.apply_agent_rate_limits(agent, &detection.external_rate_limits);
            changed |= *agent != before;
        }
        if changed {
            self.publish(ServerEvent::AgentsUpdated {
                agents: agents.clone(),
            });
        }
    }

    pub(crate) fn record_agent_rate_limits(&self, agent_id: &str, limits: Vec<RateLimit>) {
        if limits.is_empty() || self.check_agent_enabled(agent_id).is_err() {
            return;
        }
        let mut detection = self.detection.write().unwrap();
        let observed_at = now();
        if !self.save_agent_rate_limits(agent_id, &limits, observed_at) {
            return;
        }
        let detection = &mut *detection;
        if let Some(agents) = detection.agents.as_mut() {
            if let Some(agent) = agents.iter_mut().find(|agent| agent.id == agent_id) {
                let before = agent.clone();
                rate_limits::resolve(
                    agent,
                    limits,
                    Some(observed_at),
                    detection.external_rate_limits.get(agent_id),
                );
                if *agent != before {
                    self.publish(ServerEvent::AgentChanged {
                        agent: agent.clone(),
                    });
                    self.publish(ServerEvent::AgentsUpdated {
                        agents: agents.clone(),
                    });
                }
                return;
            }
        }
        detection.pending_rate_limits.insert(agent_id.into());
    }

    fn save_agent_rate_limits(
        &self,
        agent_id: &str,
        limits: &[RateLimit],
        observed_at: i64,
    ) -> bool {
        let result = self.home.change_state(|state| {
            state.agents.insert(
                agent_id.into(),
                AgentState {
                    rate_limits: limits.to_vec(),
                    rate_limits_updated_at: Some(observed_at),
                },
            );
        });
        if let Err(error) = result {
            self.home.log(&format!(
                "Could not save rate limits for {agent_id}: {error}"
            ));
            return false;
        }
        true
    }

    fn current_auth(&self, mut agents: Vec<AgentInfo>) -> Vec<AgentInfo> {
        for info in &mut agents {
            if let Ok(agent) = self.registry().get(&info.id) {
                if let Some(auth) = agent
                    .process_auth()
                    .filter(|auth| *auth != AuthState::Unknown)
                {
                    info.auth.state = auth;
                }
            }
        }
        agents
    }

    pub(crate) async fn agent_info(&self, id: &str) -> Result<AgentInfo> {
        if let Some(info) = self
            .detection
            .read()
            .unwrap()
            .agents
            .as_ref()
            .and_then(|agents| agents.iter().find(|agent| agent.id == id).cloned())
        {
            return Ok(self.current_auth(vec![info]).pop().unwrap());
        }
        if let Ok(guard) = self.detection_refresh.try_lock() {
            return self
                .agents_with_lock(false, guard)
                .await
                .into_iter()
                .find(|agent| agent.id == id)
                .ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::AgentUnavailable,
                        format!("Agent unavailable: {id}"),
                    )
                });
        }
        if self.check_agent_enabled(id).is_err() {
            let info = self
                .registry()
                .get(id)
                .ok()
                .and_then(|agent| agent.snapshot())
                .unwrap_or_else(|| crate::registry::disabled_info(id));
            return Ok(info);
        }
        let registry = self.registry();
        let agent = registry.get(id)?;
        let _guard = registry.enter(id, true).await?;
        let mut info = agent.info().await;
        self.merge_agent_rate_limits(&mut info);
        Ok(self.current_auth(vec![info]).pop().unwrap())
    }

    pub async fn authenticate(&self, params: AuthenticateParams) -> Result<AuthenticateResult> {
        self.check_agent_enabled(&params.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let result = {
            let _guard = registry.enter(&params.agent_id, true).await?;
            agent.authenticate(&params.method_id).await
        };
        let result = self.auth_result(&params.agent_id, result).await?;
        self.request_history_refresh();
        if params.agent_id != "codex" && result.url.is_none() && result.code.is_none() {
            self.set_agent_auth(&params.agent_id, AuthState::Ok).await;
        }
        Ok(result)
    }

    pub(crate) async fn auth_result<T>(&self, id: &str, result: Result<T>) -> Result<T> {
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::AuthRequired)
        {
            self.set_agent_auth(id, AuthState::Required).await;
        }
        result
    }

    pub(crate) async fn set_agent_auth(&self, id: &str, state: AuthState) {
        let _refresh = self.detection_refresh.lock().await;
        self.update_cached_auth(id, state);
    }

    fn update_cached_auth(&self, id: &str, state: AuthState) {
        let mut cache = self.detection.write().unwrap();
        let Some(agents) = cache.agents.as_mut() else {
            return;
        };
        if let Some(agent) = agents.iter_mut().find(|agent| agent.id == id) {
            if agent.auth.state == state {
                return;
            }
            agent.auth.state = state;
            self.publish(ServerEvent::AgentsUpdated {
                agents: agents.clone(),
            });
        }
    }

    pub(crate) async fn user_agent_call<T, F: Future<Output = Result<T>>>(
        &self,
        id: &str,
        call: impl FnMut() -> F,
    ) -> Result<T> {
        let registry = self.registry();
        self.user_agent_call_on(&registry, id, call).await
    }

    pub(crate) async fn user_agent_call_on<T, F: Future<Output = Result<T>>>(
        &self,
        registry: &Registry,
        id: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T> {
        let agent = registry.get(id)?;
        let _guard = registry.enter(id, true).await?;
        let result = call().await;
        if !result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::AuthRequired)
        {
            return result;
        }
        self.update_cached_auth(id, AuthState::Required);
        if agent.recover_auth().await? {
            self.update_cached_auth(id, AuthState::Ok);
            self.request_history_refresh();
            let result = call().await;
            if result
                .as_ref()
                .is_err_and(|error| error.code == ErrorCode::AuthRequired)
            {
                self.update_cached_auth(id, AuthState::Required);
            }
            return result;
        }
        result
    }

    fn option_cache_cwd(&self, cwd: Option<&Path>) -> Option<std::path::PathBuf> {
        let cwd = cwd?;
        let normalized = files::normalize(cwd);
        if self
            .home
            .quick_chat_dirs()
            .iter()
            .any(|dir| normalized.starts_with(dir))
        {
            if let Ok(scratch) = self.home.scratch_root() {
                return Some(scratch);
            }
        }
        Some(normalized)
    }

    pub(crate) async fn agent_mentions(
        &self,
        params: AgentMentionsParams,
    ) -> Result<AgentMentionsResult> {
        self.check_agent_enabled(&params.agent_id)?;
        if !self
            .agent_info(&params.agent_id)
            .await?
            .capabilities
            .mention_targets
        {
            return Ok(AgentMentionsResult::default());
        }
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let cwd = files::directory(Path::new(&params.cwd))?;
        let targets = self
            .user_agent_call_on(&registry, agent.id(), || agent.mentions(&cwd))
            .await?;
        Ok(AgentMentionsResult { targets })
    }

    pub(crate) async fn agent_options(
        &self,
        params: AgentOptionsParams,
    ) -> Result<AgentOptionsResult> {
        self.check_agent_enabled(&params.agent_id)?;
        let epoch = self.agent_config_epoch(&params.agent_id);
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let cwd = match params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(path) => Some(files::directory(Path::new(path))?),
            None => Some(self.home.scratch_root()?),
        };
        let cache_cwd = self.option_cache_cwd(cwd.as_deref());
        let info = self.agent_info(agent.id()).await?;
        let selected = params.selected.unwrap_or_default();
        let version = options_version(info.version.as_deref());
        let key = option_key(
            agent.id(),
            version.as_deref(),
            cache_cwd.as_deref(),
            &selected,
        )?;
        let independent = if agent.options_need_session() && params.prepare != Some(true) {
            self.user_agent_call_on(&registry, agent.id(), || {
                agent.options_without_session(cwd.as_deref())
            })
            .await?
        } else {
            verre_agent_api::AgentOptions::default()
        };
        let merge_independent = |cached: &mut AgentOptionsResult| {
            for option in &independent.options {
                if let Some(existing) = cached.options.iter_mut().find(|item| item.id == option.id)
                {
                    *existing = option.clone();
                } else {
                    cached.options.push(option.clone());
                }
            }
        };
        if let Some(mut cached) = (params.prepare != Some(true))
            .then(|| {
                self.home
                    .read_state(|state| state.options.get(&key).cloned())
            })
            .flatten()
        {
            merge_independent(&mut cached);
            normalize_agent_options(agent.id(), &mut cached.options);
            return Ok(cached);
        }
        // Two-tier lookup: fall back to any cached (agent, version, *, selected) snapshot from
        // another directory so switching projects does not require clicking "Load options" again.
        if params.prepare != Some(true) {
            let fallback = self.home.read_state(|state| {
                cached_elsewhere(state, agent.id(), version.as_deref(), &selected).map(|value| {
                    AgentOptionsResult {
                        options: value.options.clone(),
                        commands: Vec::new(),
                        needs_session: false,
                    }
                })
            });
            if let Some(mut cached) = fallback {
                merge_independent(&mut cached);
                normalize_agent_options(agent.id(), &mut cached.options);
                return Ok(cached);
            }
        }
        if agent.options_need_session() && params.prepare != Some(true) {
            return Ok(AgentOptionsResult {
                options: independent.options,
                commands: independent.commands,
                needs_session: true,
            });
        }
        let options = self
            .user_agent_call_on(&registry, agent.id(), || async {
                if agent.options_need_session() {
                    agent.prepare_options(cwd.as_deref(), &selected).await
                } else {
                    agent.options(cwd.as_deref(), &selected).await
                }
            })
            .await?;
        let mut result = AgentOptionsResult {
            options: options.options,
            commands: options.commands,
            needs_session: false,
        };
        normalize_agent_options(agent.id(), &mut result.options);
        {
            let epochs = self.agent_config_epochs.lock().unwrap();
            let current = epochs.get(agent.id()).copied().unwrap_or(0);
            if current == epoch {
                self.home
                    .change_state(|state| state.options.insert(key, result.clone()))?;
            }
        }
        Ok(result)
    }

    /// What a thread without a running agent shows. The options its own session last reported
    /// come first and are shown as reported. Otherwise the closest agent cache entry is used,
    /// ranked by version, model and folder; older-version entries are a last resort so an agent
    /// update never leaves the composer empty. Live options replace either on attach.
    /// The second value tells where the options came from.
    pub(crate) fn cached_thread_options(
        &self,
        summary: &ThreadSummary,
    ) -> (AgentOptionsResult, CachedOptions) {
        let own = self.store.thread_options(&summary.id).ok().flatten();
        let detection = self.detection.read().unwrap();
        let info = detection
            .agents
            .as_ref()
            .and_then(|agents| agents.iter().find(|info| info.id == summary.agent_id));
        self.home.read_state(|state| {
            let selected = state
                .threads
                .get(&summary.id)
                .map(|overlay| &overlay.options);
            let chosen = |option: &verre_proto::ConfigOption| {
                selected
                    .and_then(|selected| selected.get(&option.id))
                    .or_else(|| {
                        (option.category == ConfigCategory::Model)
                            .then_some(summary.model.as_ref())
                            .flatten()
                    })
                    .filter(|value| option.choices.iter().any(|choice| &choice.value == *value))
                    .cloned()
            };
            let entries: Vec<_> = state
                .options
                .iter()
                .filter_map(|(key, value)| {
                    let (agent, version, cwd, choices): (
                        String,
                        Option<String>,
                        Option<String>,
                        BTreeMap<String, String>,
                    ) = serde_json::from_str(key).ok()?;
                    (agent == summary.agent_id).then(|| {
                        let current = info
                            .is_none_or(|info| options_version(info.version.as_deref()) == version);
                        (current, cwd == summary.cwd, choices, value)
                    })
                })
                .collect();
            let commands = entries
                .iter()
                .filter(|(_, _, _, value)| !value.commands.is_empty())
                .max_by_key(|(current, cwd, choices, _)| (*current, *cwd, choices.is_empty()))
                .map(|(_, _, _, value)| value.commands.clone())
                .unwrap_or_default();
            if let Some(options) = own {
                let result = AgentOptionsResult {
                    options,
                    commands,
                    needs_session: false,
                };
                return (result, CachedOptions::Own);
            }
            let best = entries
                .iter()
                .filter(|(_, _, choices, value)| {
                    !value.options.is_empty()
                        && choices.iter().all(|(id, wanted)| {
                            value.options.iter().any(|option| {
                                &option.id == id && chosen(option).as_ref() == Some(wanted)
                            })
                        })
                })
                .max_by_key(|(current, cwd, choices, value)| {
                    let model = value
                        .options
                        .iter()
                        .find(|option| option.category == ConfigCategory::Model)
                        .is_some_and(|model| chosen(model).as_ref() == Some(&model.current_value));
                    (*current, model, *cwd, !choices.is_empty())
                });
            let fits = best.is_some_and(|(_, _, choices, value)| {
                value
                    .options
                    .iter()
                    .find(|option| option.category == ConfigCategory::Model)
                    .is_none_or(|model| {
                        chosen(model).is_none_or(|wanted| {
                            wanted == model.current_value || choices.get(&model.id) == Some(&wanted)
                        })
                    })
            });
            let mut options = best
                .map(|(_, _, _, value)| value.options.clone())
                .unwrap_or_default();
            for option in &mut options {
                if let Some(value) = chosen(option) {
                    option.current_value = value;
                }
            }
            normalize_agent_options(&summary.agent_id, &mut options);
            let result = AgentOptionsResult {
                options,
                commands,
                needs_session: false,
            };
            let from = if fits {
                CachedOptions::ForModel
            } else {
                CachedOptions::Other
            };
            (result, from)
        })
    }

    /// Caches the options a new session started with for its agent. Options that offer fewer
    /// than the cache shows for this directory, or for another one when this has none yet, are
    /// returned instead with the cached list they fall short of, for the thread to cache once the
    /// agent confirms a turn and to compare its options with until then: an agent without its
    /// backend can start with a partial list.
    pub(crate) async fn remember_initial_options(
        &self,
        agent_id: &str,
        cwd: &Path,
        mut options: verre_agent_api::AgentOptions,
    ) -> Result<Option<(String, AgentOptionsResult, Vec<verre_proto::ConfigOption>)>> {
        let version = options_version(self.agent_info(agent_id).await?.version.as_deref());
        let cache_cwd = self.option_cache_cwd(Some(cwd));
        let key = option_key(
            agent_id,
            version.as_deref(),
            cache_cwd.as_deref(),
            &BTreeMap::new(),
        )?;
        normalize_agent_options(agent_id, &mut options.options);
        let result = AgentOptionsResult {
            options: options.options,
            commands: options.commands,
            needs_session: false,
        };
        let unselected = BTreeMap::new();
        self.home.change_state(|state| {
            let fuller = state
                .options
                .get(&key)
                .or_else(|| cached_elsewhere(state, agent_id, version.as_deref(), &unselected))
                .filter(|cached| crate::sessions::offers_fewer(&result.options, &cached.options))
                .map(|cached| cached.options.clone());
            if let Some(fuller) = fuller {
                return Some((key, result, fuller));
            }
            state.options.insert(key, result);
            None
        })
    }

    pub(crate) async fn update_settings(&self, params: SettingsUpdateParams) -> Result<Settings> {
        let agents_changed =
            params.patch.get("agents").is_some() || params.patch.get("customAcpAgents").is_some();
        let refresh = self.detection_refresh.lock().await;
        let (updated, (voice_changed, replacement, reconfigured)) =
            self.home
                .update_settings(params.patch, |previous, current| {
                    crate::voice::validate_settings(&previous.voice, &current.voice)?;
                    let voice_changed =
                        crate::voice::engine_changed(&previous.voice, &current.voice);
                    let replacement = agents_changed
                        .then(|| self.registry().reconfigure(previous, current))
                        .transpose()?;
                    Ok((
                        voice_changed,
                        replacement,
                        reconfigured_agents(previous, current),
                    ))
                })?;
        if voice_changed {
            self.voice.unload().await;
        }
        if let Some((next, retired)) = replacement {
            let prior_agents = self.detection.read().unwrap().agents.clone();
            retired.retire();
            {
                let mut epochs = self.agent_config_epochs.lock().unwrap();
                for agent_id in &reconfigured {
                    *epochs.entry(agent_id.clone()).or_default() += 1;
                }
                self.home.change_state(|state| {
                    state.options.retain(|key, _| {
                        option_key_agent(key).is_none_or(|agent| !reconfigured.contains(&agent))
                    })
                })?;
            }
            {
                let mut reads = self.idle_options.lock().unwrap();
                reads
                    .retry
                    .retain(|(agent_id, _), _| !reconfigured.contains(agent_id));
            }
            *self.registry.write().unwrap() = Arc::new(next);
            {
                let mut detection = self.detection.write().unwrap();
                *detection = Detection {
                    agents: prior_agents,
                    external_rate_limits: std::mem::take(&mut detection.external_rate_limits),
                    ..Detection::default()
                };
            }
            self.registry_changed.send_replace(());
            tokio::spawn(async move { retired.shutdown().await });
            drop(refresh);
            self.agents(true).await;
        }
        Ok(updated)
    }

    pub(crate) fn overlay(&self, mut thread: ThreadSummary) -> ThreadSummary {
        self.home.read_state(|state| {
            if let Some(overlay) = state.threads.get(&thread.id) {
                if let Some(title) = &overlay.title {
                    thread.title.clone_from(title);
                }
                if let Some(archived) = overlay.archived {
                    if !archived || overlay.archived_at.is_none_or(|at| thread.updated_at <= at) {
                        thread.archived = archived;
                    }
                }
                if let Some(pinned) = overlay.pinned {
                    thread.pinned = pinned;
                }
            }
        });
        thread
    }

    pub(crate) fn remember_created_here(&self, id: &str) {
        if let Err(error) = self.home.change_state(|state| {
            state.threads.entry(id.to_owned()).or_default().created_here = true;
        }) {
            self.home.log(&format!(
                "Could not remember {id} as created in Verre: {error}"
            ));
        }
    }

    pub(crate) fn created_here(&self, id: &str) -> bool {
        self.home.read_state(|state| {
            state
                .threads
                .get(id)
                .is_some_and(|overlay| overlay.created_here)
        })
    }

    pub(crate) fn overlay_with_live(&self, mut thread: ThreadSummary) -> ThreadSummary {
        if let Some(actor) = self.sessions.get(&thread.id) {
            actor.live_overlay_into(&mut thread);
        }
        self.overlay(thread)
    }

    pub(crate) fn thread_changed(&self, thread: ThreadSummary) {
        let overlaid = self.overlay(thread.clone());
        if let Err(error) = self.store.attached(&thread, &overlaid.title) {
            self.home
                .log(&format!("Could not save attached thread: {error}"));
        }
        if thread.cwd.is_some() {
            self.project_refresh_requested
                .store(true, Ordering::Release);
        }
        self.publish(ServerEvent::ThreadsUpserted {
            threads: vec![overlaid],
        });
        self.push_thread_changed(&thread);
    }

    pub(crate) fn update_thread(&self, params: ThreadUpdateParams) -> Result<ThreadSummary> {
        let existing = self.store.get(&params.thread_id)?;
        let actor = self.sessions.get(&params.thread_id);
        if existing.is_none() && actor.is_none() {
            return Err(not_found("Unknown thread"));
        }
        let archive_changed = params.archived.is_some();
        let title_changed = params.title.is_some();
        let current_updated_at = match (&existing, &actor) {
            (Some(thread), Some(live)) => thread.updated_at.max(live.updated_at()),
            (Some(thread), None) => thread.updated_at,
            (None, Some(live)) => live.updated_at(),
            (None, None) => 0,
        };
        self.home.change_state(|state| {
            let overlay = state.threads.entry(params.thread_id.clone()).or_default();
            if params.title.is_some() {
                overlay.title = params.title;
            }
            if let Some(archived) = params.archived {
                overlay.archived = Some(archived);
                overlay.archived_at = archived.then_some(current_updated_at);
            }
            if params.pinned.is_some() {
                overlay.pinned = params.pinned;
            }
        })?;
        if archive_changed {
            self.project_refresh_requested
                .store(true, Ordering::Release);
        }
        if let Some(existing) = existing.as_ref().filter(|_| title_changed) {
            let title = self.overlay(existing.clone()).title;
            self.store.rename(&params.thread_id, &title)?;
        }
        if let Some(actor) = actor {
            return Ok(actor.overlay_changed());
        }
        let thread = self.overlay(existing.unwrap());
        self.publish(ServerEvent::ThreadsUpserted {
            threads: vec![thread.clone()],
        });
        Ok(thread)
    }

    pub(crate) fn acknowledge_failure(
        &self,
        params: ThreadAcknowledgeFailureParams,
    ) -> Result<ThreadSummary> {
        if let Some(thread) = self.sessions.get(&params.thread_id) {
            return Ok(thread.acknowledge_failure(&params.failure_id));
        }
        self.store
            .get(&params.thread_id)?
            .map(|thread| self.overlay_with_live(thread))
            .ok_or_else(|| not_found("Unknown thread"))
    }

    pub(crate) fn archive_project_threads(
        &self,
        params: ProjectAddParams,
    ) -> Result<ProjectArchiveResult> {
        let path = Path::new(&params.path);
        if !path.is_absolute() {
            return Err(bad_request("Expected an absolute project path"));
        }
        let path = files::normalize(path);
        let cwd = path.to_string_lossy();
        let filter = Filter {
            cwd: Some(&cwd),
            ..Filter::default()
        };
        let indexed = self.store.list(
            &filter,
            usize::try_from(i64::MAX).unwrap_or(usize::MAX),
            &self.overlay_json()?,
        )?;
        let candidates: Vec<_> = indexed
            .into_iter()
            .map(|thread| self.overlay_with_live(thread))
            .filter(|thread| {
                !thread.live
                    && matches!(thread.status, ThreadStatus::Idle | ThreadStatus::Error)
                    && !thread.archived
                    && !thread.pinned
            })
            .collect();
        if candidates.is_empty() {
            return Ok(ProjectArchiveResult {
                archived_count: 0,
                archived_thread_ids: Vec::new(),
            });
        }

        let ids = self.home.change_state(|state| {
            candidates
                .into_iter()
                .filter_map(|thread| {
                    let overlay = state.threads.entry(thread.id.clone()).or_default();
                    let currently_archived = overlay.archived == Some(true)
                        && overlay.archived_at.is_none_or(|at| thread.updated_at <= at);
                    if overlay.pinned == Some(true) || currently_archived {
                        return None;
                    }
                    overlay.archived = Some(true);
                    overlay.archived_at = Some(thread.updated_at);
                    Some(thread)
                })
                .collect::<Vec<_>>()
        })?;
        let archived_count = ids.len().try_into().unwrap_or(u32::MAX);
        let archived_thread_ids: Vec<String> = ids.iter().map(|thread| thread.id.clone()).collect();
        if archived_count != 0 {
            self.project_refresh_requested
                .store(true, Ordering::Release);
            for threads in ids.chunks(32) {
                let mut updates = Vec::new();
                for thread in threads {
                    if let Some(actor) = self.sessions.get(&thread.id) {
                        actor.overlay_changed();
                    } else {
                        updates.push(self.overlay(thread.clone()));
                    }
                }
                if !updates.is_empty() {
                    self.publish(ServerEvent::ThreadsUpserted { threads: updates });
                }
            }
        }
        Ok(ProjectArchiveResult {
            archived_count,
            archived_thread_ids,
        })
    }

    pub(crate) fn wake_archived_thread(&self, thread_id: &str) {
        let is_archived = self.home.read_state(|state| {
            state
                .threads
                .get(thread_id)
                .is_some_and(|overlay| overlay.archived == Some(true))
        });
        if !is_archived {
            return;
        }
        let cleared = self
            .home
            .change_state(|state| {
                let Some(overlay) = state.threads.get_mut(thread_id) else {
                    return false;
                };
                if overlay.archived != Some(true) {
                    return false;
                }
                overlay.archived = None;
                overlay.archived_at = None;
                true
            })
            .unwrap_or(false);
        if !cleared {
            return;
        }
        self.project_refresh_requested
            .store(true, Ordering::Release);
        if let Some(actor) = self.sessions.get(thread_id) {
            actor.overlay_changed();
        } else if let Ok(Some(existing)) = self.store.get(thread_id) {
            self.publish(ServerEvent::ThreadsUpserted {
                threads: vec![self.overlay(existing)],
            });
        }
    }

    pub fn threads(&self, params: ThreadsListParams) -> Result<ThreadsListResult> {
        let cursor: Option<(i64, String)> = params
            .cursor
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| bad_request("Invalid thread cursor"))?;
        let project = params.project_path.map(|path| {
            files::normalize(Path::new(&path))
                .to_string_lossy()
                .into_owned()
        });
        let limit = page_limit(params.limit, 100, 500);
        let filter = Filter {
            cwd: project.as_deref(),
            agents: params.agent_ids.as_deref(),
            sources: params.sources.as_deref(),
            parent: params.parent_id.as_deref(),
            children: params.include_children.unwrap_or(false),
            archived: params.include_archived.unwrap_or(false),
            include_internal: params.include_internal.unwrap_or(false),
            cursor,
        };
        let mut threads = self.store.list(&filter, limit + 1, &self.overlay_json()?)?;
        let next_cursor = if threads.len() > limit {
            threads.pop();
            let last = threads.last().unwrap();
            Some(serde_json::to_string(&(last.updated_at, &last.id)).map_err(internal)?)
        } else {
            None
        };
        Ok(ThreadsListResult {
            threads: threads
                .into_iter()
                .map(|thread| self.overlay_with_live(thread))
                .collect(),
            next_cursor,
        })
    }

    pub(crate) fn active_threads(&self) -> Result<ThreadsListResult> {
        let threads = self
            .store
            .active_roots()?
            .into_iter()
            .map(|thread| self.overlay_with_live(thread))
            .filter(|thread| {
                matches!(
                    thread.status,
                    ThreadStatus::Running | ThreadStatus::AwaitingInput
                ) || (thread.status == ThreadStatus::Error && thread.unseen_failure_id.is_some())
            })
            .collect();
        Ok(ThreadsListResult {
            threads,
            next_cursor: None,
        })
    }

    fn overlay_json(&self) -> Result<String> {
        self.home
            .read_state(|state| serde_json::to_string(&state.threads))
            .map_err(internal)
    }

    pub fn search(&self, params: SearchParams) -> Result<SearchResult> {
        self.search_threads(params, None, None)
    }

    pub fn search_threads(
        &self,
        params: SearchParams,
        agent: Option<&str>,
        parent: Option<&str>,
    ) -> Result<SearchResult> {
        let hidden: Vec<_> = if params.include_hidden.unwrap_or(false) {
            Vec::new()
        } else {
            self.home.read_state(|state| {
                state
                    .projects
                    .iter()
                    .filter(|(_, project)| project.hidden)
                    .map(|(path, _)| files::normalize(Path::new(path)))
                    .collect()
            })
        };
        let mut hits = self.store.search(
            params.query.trim(),
            page_limit(params.limit, 50, 500),
            &self.overlay_json()?,
            SearchScope {
                agent,
                parent,
                include_internal: params.include_internal.unwrap_or(false),
            },
            |thread| {
                hidden.is_empty()
                    || thread
                        .cwd
                        .as_ref()
                        .is_none_or(|cwd| !hidden.contains(&files::normalize(Path::new(cwd))))
            },
        )?;
        for hit in &mut hits {
            hit.thread = self.overlay_with_live(hit.thread.clone());
        }
        Ok(SearchResult { hits })
    }

    pub fn indexed_thread(&self, id: &str) -> Result<Option<ThreadSummary>> {
        Ok(self
            .store
            .get(id)?
            .map(|thread| self.overlay_with_live(thread)))
    }

    pub fn links(&self) -> Result<Vec<(String, ThreadParent)>> {
        self.store.links()
    }

    pub(crate) fn projects(&self) -> Result<Vec<Project>> {
        let mut projects = BTreeMap::new();
        for activity in self.store.projects(&self.overlay_json()?)? {
            let mut project = project_at(activity.path.clone());
            project.thread_count = activity.thread_count;
            project.last_activity_at = Some(activity.last_activity_at);
            project.root_thread_count = activity.root_thread_count;
            project.last_root_activity_at = activity.last_root_activity_at;
            projects.insert(activity.path, project);
        }
        self.home.read_state(|state| {
            for (path, overlay) in &state.projects {
                if overlay.added || overlay.hidden {
                    projects
                        .entry(path.clone())
                        .or_insert_with(|| project_at(path.clone()));
                }
                if let Some(project) = projects.get_mut(path) {
                    if let Some(name) = &overlay.name {
                        project.name.clone_from(name);
                    }
                    project.pinned = overlay.pinned;
                    project.hidden = overlay.hidden;
                    project.added = overlay.added;
                }
            }
        });
        let mut projects: Vec<_> = projects.into_values().collect();
        projects.sort_by(|left, right| {
            right
                .exists
                .cmp(&left.exists)
                .then_with(|| right.pinned.cmp(&left.pinned))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.path.cmp(&right.path))
        });
        Ok(projects)
    }

    pub(crate) fn add_project(&self, params: ProjectAddParams) -> Result<Project> {
        let path = files::directory(Path::new(&params.path))?
            .to_string_lossy()
            .into_owned();
        self.home.change_state(|state| {
            let overlay = state.projects.entry(path.clone()).or_default();
            overlay.added = true;
            overlay.hidden = false;
        })?;
        self.project_changed(&path)
    }

    /// Takes the path exactly as `projects.list` reports it, so a paired device's request never
    /// makes the host touch a path it does not already list.
    pub(crate) fn remove_project(&self, params: ProjectAddParams) -> Result<()> {
        let path = params.path;
        let project = self
            .projects()?
            .into_iter()
            .find(|project| project.path == path)
            .ok_or_else(|| not_found("Unknown project"))?;
        if project.thread_count > 0 {
            return Err(bad_request(
                "Sessions still point at this folder, so it stays listed. Hide it instead.",
            ));
        }
        let removed = self.home.change_state(|state| {
            if state
                .projects
                .get(&path)
                .is_some_and(|overlay| overlay.added)
            {
                state.projects.remove(&path);
                true
            } else {
                false
            }
        })?;
        if !removed {
            return Err(bad_request("Only manually added projects can be removed"));
        }
        self.publish_projects();
        Ok(())
    }

    pub(crate) fn update_project(&self, params: ProjectUpdateParams) -> Result<Project> {
        let path = files::normalize(Path::new(&params.path))
            .to_string_lossy()
            .into_owned();
        if !self.projects()?.iter().any(|project| project.path == path) {
            return Err(not_found("Unknown project"));
        }
        self.home.change_state(|state| {
            let overlay = state.projects.entry(path.clone()).or_default();
            if params.name.is_some() {
                overlay.name = params.name;
            }
            if let Some(pinned) = params.pinned {
                overlay.pinned = pinned;
            }
            if let Some(hidden) = params.hidden {
                overlay.hidden = hidden;
            }
        })?;
        self.project_changed(&path)
    }

    fn project_changed(&self, path: &str) -> Result<Project> {
        let projects = self.projects()?;
        let project = projects
            .iter()
            .find(|project| project.path == path)
            .cloned()
            .ok_or_else(|| not_found("Unknown project"))?;
        self.publish(ServerEvent::ProjectsUpdated { projects });
        Ok(project)
    }

    pub(crate) fn publish_projects(&self) {
        match self.projects() {
            Ok(projects) => self.publish(ServerEvent::ProjectsUpdated { projects }),
            Err(error) => self.home.log(&format!("Could not list projects: {error}")),
        }
    }

    pub(crate) fn voice_status(&self) -> Result<VoiceStatus> {
        let root = self.home.voice_root()?;
        let settings = self.home.settings();
        Ok(self.voice.status(&root, &settings.voice))
    }

    pub(crate) async fn voice_install(
        self: &Arc<Self>,
        params: VoiceModelParams,
    ) -> Result<VoiceStatus> {
        let settings = self.home.settings();
        let core = Arc::clone(self);
        let publisher = Arc::clone(self);
        self.voice
            .install(
                move || core.home.voice_root(),
                &settings.voice,
                params.model_id.as_deref(),
                move |event| publisher.publish(event),
            )
            .await
    }

    pub(crate) async fn voice_uninstall(&self, params: VoiceModelParams) -> Result<VoiceStatus> {
        let settings = self.home.settings();
        self.voice
            .uninstall(
                || self.home.voice_root(),
                &settings.voice,
                params.model_id.as_deref(),
            )
            .await
    }

    pub(crate) async fn voice_transcribe(
        &self,
        params: VoiceTranscribeParams,
    ) -> Result<VoiceTranscribeResult> {
        let settings = self.home.settings();
        let level = crate::voice::audio_level(&params.audio_base64);
        let engine = crate::voice::engine_name(&settings.voice);
        let result = self
            .voice
            .transcribe(|| self.home.voice_root(), &settings.voice, params)
            .await;
        let audio = level.map_or_else(
            || "unreadable audio".to_owned(),
            |(ms, peak)| format!("{:.1} s audio, peak {peak:.2}", ms as f64 / 1000.0),
        );
        self.home.log(&match &result {
            Ok(result) => format!(
                "voice: {audio}, {engine}, {} ms, {} chars",
                result.duration_ms,
                result.text.chars().count()
            ),
            Err(error) => format!("voice: {audio}, {engine}, failed ({:?})", error.code),
        });
        result
    }

    pub(crate) async fn voice_cleanup(
        &self,
        params: VoiceCleanupParams,
    ) -> Result<VoiceCleanupResult> {
        let settings = self.home.settings();
        self.voice.cleanup(&settings.voice, params.text).await
    }

    pub fn voice_warmup(&self) {
        if let Ok(root) = self.home.voice_root() {
            let settings = self.home.settings();
            self.voice.warmup(root, settings.voice);
        }
    }

    pub(crate) async fn storage_status(self: &Arc<Self>) -> Result<StorageStatus> {
        let core = Arc::clone(self);
        tokio::task::spawn_blocking(move || crate::locations::status(&core.home))
            .await
            .map_err(internal)?
    }

    /// Changes where quick chats or voice models are kept. Voice models move with the folder;
    /// quick chats already started stay where they are, because each agent resumes a session in
    /// the folder it started in.
    pub(crate) async fn set_storage(
        self: &Arc<Self>,
        params: StorageSetParams,
    ) -> Result<StorageStatus> {
        let _change = self.storage_change.lock().await;
        let dir = crate::locations::chosen(&self.home, params.kind, params.path.as_deref())?;

        match params.kind {
            StorageKind::QuickChats => self.home.set_quick_chat_dir(dir)?,
            StorageKind::Voice => {
                let from = self.home.voice_root()?;
                let to = dir
                    .clone()
                    .unwrap_or_else(|| self.home.default_dir("voice"));
                if from != to {
                    let core = Arc::clone(self);
                    let publisher = Arc::clone(self);
                    self.voice
                        .relocate(
                            move |progress| {
                                crate::locations::move_voice(&core.home, &from, &to, progress)
                            },
                            move |event| publisher.publish(event),
                        )
                        .await?;
                }
            }
        }
        let status = self.storage_status().await?;
        self.publish(ServerEvent::StorageUpdated {
            status: status.clone(),
        });
        Ok(status)
    }
}

/// Where the options shown for a thread without a running agent came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CachedOptions {
    /// What the thread's own session last reported.
    Own,
    /// What the agent offers with the thread's model.
    ForModel,
    /// Nothing yet, or what the agent offers with another model, so choices that depend on the
    /// model, such as effort, may not fit.
    Other,
}

/// Cached options are keyed by the agent's version and Verre's own, because an adapter can report
/// different options after Verre updates.
fn options_version(agent: Option<&str>) -> Option<String> {
    agent.map(|agent| format!("{agent} verre/{}", env!("CARGO_PKG_VERSION")))
}

/// Options cached for this agent version and selection in some other directory.
fn cached_elsewhere<'a>(
    state: &'a crate::home::State,
    agent: &str,
    version: Option<&str>,
    selected: &BTreeMap<String, String>,
) -> Option<&'a AgentOptionsResult> {
    state.options.iter().find_map(|(key, value)| {
        let (stored_agent, stored_version, _, stored_selected): (
            String,
            Option<String>,
            Option<String>,
            BTreeMap<String, String>,
        ) = serde_json::from_str(key).ok()?;
        (stored_agent == agent
            && stored_version.as_deref() == version
            && &stored_selected == selected
            && !value.options.is_empty())
        .then_some(value)
    })
}

/// The agent an `option_key` belongs to.
fn option_key_agent(key: &str) -> Option<String> {
    let parts: Vec<Value> = serde_json::from_str(key).ok()?;
    parts.first()?.as_str().map(str::to_owned)
}

/// Agents whose launch settings differ between the two, built in or custom.
fn reconfigured_agents(previous: &Settings, current: &Settings) -> BTreeSet<String> {
    let mut changed: BTreeSet<String> = previous
        .agents
        .keys()
        .chain(current.agents.keys())
        .filter(|id| previous.agents.get(*id) != current.agents.get(*id))
        .cloned()
        .collect();
    let custom = |settings: &Settings, id: &str| {
        settings
            .custom_acp_agents
            .iter()
            .find(|agent| agent.id == id)
            .cloned()
    };
    for agent in previous
        .custom_acp_agents
        .iter()
        .chain(&current.custom_acp_agents)
    {
        if custom(previous, &agent.id) != custom(current, &agent.id) {
            changed.insert(agent.id.clone());
        }
    }
    changed
}

fn option_key(
    agent: &str,
    version: Option<&str>,
    cwd: Option<&Path>,
    selected: &BTreeMap<String, String>,
) -> Result<String> {
    serde_json::to_string(&(agent, version, cwd, selected)).map_err(internal)
}

pub(crate) fn summary(agent_id: &str, record: SessionRecord) -> ThreadSummary {
    let record = record.classify(agent_id);
    ThreadSummary {
        id: format!("{agent_id}:{}", record.native_id),
        agent_id: agent_id.into(),
        native_id: record.native_id,
        title: record.title,
        preview: record.preview,
        cwd: record
            .cwd
            .map(|path| files::normalize(&path).to_string_lossy().into_owned()),
        created_at: record.created_at,
        updated_at: record.updated_at,
        source: record.source,
        origin: record.origin,
        status: ThreadStatus::Idle,
        unseen_failure_id: None,
        live: false,
        resumable: record.resumable,
        parent: None,
        child_count: 0,
        model: record.model,
        archived: false,
        pinned: false,
        internal: record.internal,
    }
}

fn project_at(path: String) -> Project {
    let folder = Path::new(&path);
    Project {
        name: folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone()),
        exists: folder.is_dir(),
        path,
        pinned: false,
        hidden: false,
        added: false,
        thread_count: 0,
        last_activity_at: None,
        root_thread_count: 0,
        last_root_activity_at: None,
    }
}

pub(crate) fn in_project(path: &Path, projects: &[Project]) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    projects.iter().any(|project| {
        let root_path = Path::new(&project.path);
        !files::is_link_or_reparse(root_path).unwrap_or(true)
            && std::fs::canonicalize(root_path).is_ok_and(|root| path.starts_with(root))
    })
}

pub(crate) fn check_project_path(path: &Path, projects: &[Project]) -> Result<()> {
    if in_project(path, projects) {
        return Ok(());
    }
    Err(outside_projects())
}

fn outside_projects() -> AgentError {
    AgentError::new(
        ErrorCode::Unauthorized,
        "Path is outside known project roots",
    )
}

/// The existing directory `path` names inside a known project root, for a paired device. The path
/// as written must already be inside a root, so a request for anything else, such as a network
/// share, never touches the file system; links are then resolved and checked again.
pub(crate) fn project_directory(path: &Path, projects: &[Project]) -> Result<std::path::PathBuf> {
    let written = files::lexical(path).ok_or_else(outside_projects)?;
    let root = projects
        .iter()
        .filter_map(|project| {
            let root_parts = files::lexical(Path::new(&project.path))?;
            written
                .starts_with(&root_parts)
                .then_some((root_parts.len(), Path::new(&project.path)))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, root)| root)
        .ok_or_else(outside_projects)?;
    let safe_path = files::reject_links_under(root, path).map_err(|_| outside_projects())?;
    let path = files::directory(&safe_path).map_err(|_| outside_projects())?;
    check_project_path(&path, projects)?;
    Ok(path)
}

fn window_language(prefs: &Value) -> Option<String> {
    let lang = prefs.get("language").and_then(Value::as_str)?;
    matches!(
        lang,
        "en" | "zh" | "zh-Hant" | "ja" | "ko" | "es" | "de" | "fr" | "system"
    )
    .then(|| lang.to_owned())
}

fn window_theme(prefs: &Value) -> WindowTheme {
    WindowTheme {
        theme: prefs
            .get("theme")
            .and_then(Value::as_str)
            .map(str::to_owned),
        background: prefs
            .get("themeBg")
            .and_then(Value::as_str)
            .filter(|color| {
                color.strip_prefix('#').is_some_and(|hex| {
                    hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            })
            .map(str::to_owned),
    }
}

fn normalize_agent_options(agent_id: &str, options: &mut [verre_proto::ConfigOption]) {
    #[cfg(feature = "acp")]
    if agent_id == "antigravity" {
        verre_agent_acp::ensure_antigravity_turbo_option(options);
    }
    #[cfg(not(feature = "acp"))]
    let _ = agent_id;
    verre_agent_api::normalize_option_danger(options);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn data_dir_matches_quick_chat_folders_when_reached_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("moved");
        let link = root.path().join(".verre");
        std::fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&real)
            .output()
            .unwrap()
            .status
            .success());
        let home = Home::open(link, root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let chat = core.home.create_scratch_dir("Quick question").unwrap();
        let data_dir = std::path::PathBuf::from(core.app_info(false).data_dir);
        assert_eq!(chat.parent(), Some(data_dir.join("scratch").as_path()));
        assert_eq!(data_dir, files::normalize(&real));
    }

    #[test]
    fn only_reconfigured_agents_lose_their_cached_options() {
        let mut previous = Settings::default();
        previous.agents.insert(
            "codex".into(),
            AgentSettings {
                enabled: true,
                ..Default::default()
            },
        );
        previous
            .agents
            .insert("claude".into(), AgentSettings::default());
        let mut current = previous.clone();
        current
            .agents
            .get_mut("codex")
            .unwrap()
            .env
            .insert("EXAMPLE".into(), "1".into());
        current
            .agents
            .insert("kiro".into(), AgentSettings::default());
        assert_eq!(
            reconfigured_agents(&previous, &current),
            BTreeSet::from(["codex".to_owned(), "kiro".to_owned()])
        );
        let key = option_key("codex", Some("1.0"), None, &BTreeMap::new()).unwrap();
        assert_eq!(option_key_agent(&key).as_deref(), Some("codex"));
    }

    #[tokio::test]
    async fn chosen_storage_folders_hold_new_quick_chats_and_the_voice_models() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let set = |kind, path: Option<&Path>| {
            core.set_storage(StorageSetParams {
                kind,
                path: path.map(|path| path.to_string_lossy().into_owned()),
            })
        };

        let earlier = core.home.create_scratch_dir("Earlier").unwrap();
        let chats = root.path().join("Chats");
        let status = set(StorageKind::QuickChats, Some(&chats)).await.unwrap();
        let chats = files::normalize(&chats);
        assert_eq!(status.quick_chats.path, chats.to_string_lossy());
        assert_eq!(status.earlier_quick_chats.len(), 1);
        let info = core.app_info(false);
        assert_eq!(info.quick_chat_dirs[0], chats.to_string_lossy());
        assert_eq!(info.quick_chat_dirs.len(), 2);
        let chat = core.home.create_scratch_dir("Later").unwrap();
        assert_eq!(chat.parent(), Some(chats.as_path()));
        assert_eq!(core.option_cache_cwd(Some(&chat)), Some(chats.clone()));
        assert_eq!(core.option_cache_cwd(Some(&earlier)), Some(chats.clone()));

        let default_voice = core.home.voice_root().unwrap();
        let model = Path::new("models").join("sense-voice").join("model.onnx");
        std::fs::create_dir_all(default_voice.join(&model).parent().unwrap()).unwrap();
        std::fs::write(default_voice.join(&model), b"weights").unwrap();
        let voice = root.path().join("Voice models");
        std::fs::create_dir(&voice).unwrap();
        assert!(set(StorageKind::Voice, Some(&chats)).await.is_err());
        let status = set(StorageKind::Voice, Some(&voice)).await.unwrap();
        assert!(status.voice.custom);
        assert_eq!(status.voice.bytes, 7);
        assert_eq!(core.home.voice_root().unwrap(), files::normalize(&voice));
        assert!(!default_voice.exists());
        assert_eq!(std::fs::read(voice.join(&model)).unwrap(), b"weights");

        let status = set(StorageKind::Voice, None).await.unwrap();
        assert!(!status.voice.custom);
        assert_eq!(
            std::fs::read(default_voice.join(&model)).unwrap(),
            b"weights"
        );
        assert!(!voice.exists());
        set(StorageKind::QuickChats, None).await.unwrap();
        assert_eq!(
            core.app_info(false).quick_chat_dirs,
            [
                core.home
                    .default_dir("scratch")
                    .to_string_lossy()
                    .into_owned(),
                chats.to_string_lossy().into_owned()
            ]
        );
    }

    #[test]
    fn project_archive_only_changes_inactive_unpinned_roots_in_that_project() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let other = root.path().join("other");
        for path in [&project, &other] {
            std::fs::create_dir(path).unwrap();
        }
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        for (native_id, cwd, live, pinned) in [
            ("first", &project, false, false),
            ("second", &project, false, false),
            ("active", &project, true, false),
            ("pinned", &project, false, true),
            ("elsewhere", &other, false, false),
        ] {
            let mut thread = summary(
                "deepseek",
                SessionRecord {
                    native_id: native_id.into(),
                    title: native_id.into(),
                    preview: None,
                    cwd: Some(cwd.clone()),
                    created_at: None,
                    updated_at: 1,
                    source: ThreadSource::Cli,
                    origin: None,
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal: false,
                },
            );
            thread.live = live;
            core.store.attached(&thread, &thread.title).unwrap();
            if pinned {
                core.update_thread(ThreadUpdateParams {
                    thread_id: thread.id,
                    pinned: Some(true),
                    archived: None,
                    title: None,
                })
                .unwrap();
            }
        }
        let archive = || {
            core.archive_project_threads(ProjectAddParams {
                path: project.to_string_lossy().into_owned(),
            })
            .unwrap()
            .archived_count
        };
        assert_eq!(archive(), 2);
        assert_eq!(archive(), 0);
        for (id, archived) in [
            ("first", true),
            ("second", true),
            ("active", false),
            ("pinned", false),
            ("elsewhere", false),
        ] {
            let thread = core.store.get(&format!("deepseek:{id}")).unwrap().unwrap();
            assert_eq!(core.overlay(thread).archived, archived);
        }
        let restored = core
            .update_thread(ThreadUpdateParams {
                thread_id: "deepseek:first".into(),
                pinned: None,
                archived: Some(false),
                title: None,
            })
            .unwrap();
        assert!(!restored.archived);
    }

    #[test]
    fn theme_watch_tracks_only_local_preferences() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        home.change_state(|state| {
            state
                .prefs
                .insert("local".into(), json!({"theme":"dark", "themeBg":"#f5edd8"}))
        })
        .unwrap();
        let core = Core::new(home, Registry::default());
        let mut theme = core.theme_watch();
        assert_eq!(theme.borrow().theme.as_deref(), Some("dark"));
        assert_eq!(theme.borrow().background.as_deref(), Some("#f5edd8"));
        core.prefs_set("remote", json!({"theme":"light", "themeBg":"#ffffff"}))
            .unwrap();
        assert!(!theme.has_changed().unwrap());
        for expected in ["light", "system"] {
            core.prefs_set("local", json!({"theme":expected, "themeBg":"#f5edd8"}))
                .unwrap();
            assert!(theme.has_changed().unwrap());
            assert_eq!(theme.borrow_and_update().theme.as_deref(), Some(expected));
        }
        core.prefs_set("local", json!({"theme":"system", "themeBg":"#FEF9EF"}))
            .unwrap();
        assert!(theme.has_changed().unwrap());
        assert_eq!(
            theme.borrow_and_update().background.as_deref(),
            Some("#FEF9EF")
        );
        for (invalid, changed) in [("red", true), ("#12345", false)] {
            core.prefs_set("local", json!({"theme":"system", "themeBg":invalid}))
                .unwrap();
            assert_eq!(theme.has_changed().unwrap(), changed);
            assert_eq!(theme.borrow_and_update().background, None);
        }
        core.prefs_set("local", json!({})).unwrap();
        assert_eq!(*theme.borrow_and_update(), WindowTheme::default());
    }

    #[test]
    fn thread_pin_persists_in_local_state_and_publishes() {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join(".verre");
        let home = Home::open(app_dir.clone(), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let thread = summary(
            "devin",
            SessionRecord {
                native_id: "stored".into(),
                title: "Original".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 1,
                source: ThreadSource::Cli,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        core.store.mark(&thread, None, "1", &thread.title).unwrap();
        let mut events = core.events.subscribe();
        let update = |core: &Core, pinned| {
            core.update_thread(ThreadUpdateParams {
                thread_id: thread.id.clone(),
                pinned,
                title: None,
                archived: None,
            })
            .unwrap()
        };
        assert!(update(&core, Some(true)).pinned);
        assert!(
            matches!(&*events.try_recv().unwrap(), ServerEvent::ThreadsUpserted { threads } if threads[0].pinned)
        );
        assert!(!core.store.get(&thread.id).unwrap().unwrap().pinned);
        let state: Value =
            serde_json::from_slice(&std::fs::read(app_dir.join("state.json")).unwrap()).unwrap();
        assert_eq!(state["threads"][&thread.id]["pinned"], true);
        drop(core);
        let home = Home::open(app_dir, root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        assert!(core.threads(ThreadsListParams::default()).unwrap().threads[0].pinned);
        assert!(update(&core, None).pinned);
        assert!(!update(&core, Some(false)).pinned);
    }

    #[tokio::test]
    async fn desktop_notification_respects_settings_and_emits_navigation() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let mut notifications = core.notify_subscribe();
        let mut badge = core.badge_watch();
        let mut language = core.language_watch();
        assert_eq!(*badge.borrow(), 0);
        assert_eq!(*language.borrow(), None);
        core.set_badge(3);
        assert!(badge.has_changed().unwrap());
        assert_eq!(*badge.borrow_and_update(), 3);
        core.prefs_set("local", json!({"language": "zh"})).unwrap();
        assert!(language.has_changed().unwrap());
        assert_eq!(language.borrow_and_update().as_deref(), Some("zh"));
        for expected in ["zh-Hant", "ja", "ko", "es", "de", "fr", "en", "system"] {
            core.prefs_set("local", json!({"language": expected}))
                .unwrap();
            assert!(language.has_changed().unwrap());
            assert_eq!(language.borrow_and_update().as_deref(), Some(expected));
        }
        for (invalid, changed) in [
            (json!({"language": 42}), true),
            (json!({"language": "pt"}), false),
        ] {
            core.prefs_set("local", invalid).unwrap();
            assert_eq!(language.has_changed().unwrap(), changed);
            assert_eq!(*language.borrow_and_update(), None);
        }
        let params = NotifyParams {
            title: "Finished".into(),
            body: "Done".into(),
            thread_id: Some("devin:stored".into()),
        };
        core.notify(params.clone());
        assert_eq!(
            notifications.try_recv().unwrap().thread_id,
            params.thread_id
        );
        core.update_settings(SettingsUpdateParams {
            patch: json!({"notifications": {"mode": "sound"}}),
        })
        .await
        .unwrap();
        assert!(core.home.settings().notifications_enabled);
        core.notify(params.clone());
        assert!(matches!(
            notifications.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        core.update_settings(SettingsUpdateParams {
            patch: json!({"notifications": {"mode": "notifications_and_sound"}}),
        })
        .await
        .unwrap();
        core.notify(params.clone());
        assert!(notifications.try_recv().is_ok());
        core.update_settings(SettingsUpdateParams {
            patch: json!({"notificationsEnabled": false}),
        })
        .await
        .unwrap();
        assert_eq!(
            core.home.settings().notifications.mode,
            NotificationMode::Off
        );
        core.notify(params);
        assert!(matches!(
            notifications.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let mut events = core.events.subscribe();
        core.emit_navigate("devin:stored".into());
        assert!(
            matches!(&*events.try_recv().unwrap(), ServerEvent::AppNavigate { thread_id } if thread_id == "devin:stored")
        );
    }

    #[test]
    fn thread_visibility_and_project_root_activity() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let records = [
            ("root", ThreadSource::Cli, None, "Root", None, None, false),
            ("exec", ThreadSource::Exec, None, "Exec", None, None, false),
            (
                "compact",
                ThreadSource::Unknown,
                Some("subAgentCompact"),
                "Compact",
                None,
                Some("codex:root"),
                false,
            ),
            (
                "verre",
                ThreadSource::Verre,
                None,
                "Verre",
                None,
                None,
                false,
            ),
            (
                "projection",
                ThreadSource::Unknown,
                Some("history projection"),
                "Codex thread",
                None,
                None,
                false,
            ),
            (
                "child",
                ThreadSource::Cli,
                None,
                "Interactive child",
                None,
                Some("codex:root"),
                false,
            ),
            (
                "archived",
                ThreadSource::Cli,
                None,
                "Archived",
                None,
                None,
                true,
            ),
        ];
        for (position, (id, source, origin, title, preview, parent, archived)) in
            records.into_iter().enumerate()
        {
            let mut thread = summary(
                "codex",
                SessionRecord {
                    native_id: id.into(),
                    title: title.into(),
                    preview: preview.map(str::to_owned),
                    cwd: Some(root.path().into()),
                    created_at: None,
                    updated_at: position as i64 + 10,
                    source,
                    origin: origin.map(str::to_owned),
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal: false,
                },
            );
            thread.archived = archived;
            core.store.mark(&thread, parent, id, title).unwrap();
        }
        let list = |params| core.threads(params).unwrap().threads;
        let roots = list(ThreadsListParams::default());
        assert_eq!(
            roots
                .iter()
                .map(|thread| thread.native_id.as_str())
                .collect::<Vec<_>>(),
            ["verre", "root"]
        );
        let all = list(ThreadsListParams {
            include_internal: Some(true),
            include_children: Some(true),
            ..Default::default()
        });
        let internal = all
            .iter()
            .filter(|thread| thread.internal)
            .map(|thread| thread.native_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(internal, ["projection", "compact", "exec"]);
        let exec = list(ThreadsListParams {
            sources: Some(vec![ThreadSource::Exec]),
            ..Default::default()
        });
        assert_eq!(exec[0].native_id, "exec");
        let children = list(ThreadsListParams {
            parent_id: Some("codex:root".into()),
            ..Default::default()
        });
        assert_eq!(children.len(), 2);
        assert!(children[1].internal);
        assert_eq!(children[1].parent.as_ref().unwrap().thread_id, "codex:root");
        assert_eq!(core.links().unwrap().len(), 2);

        let project = core.projects().unwrap().pop().unwrap();
        assert_eq!(
            (project.thread_count, project.last_activity_at),
            (7, Some(16))
        );
        assert_eq!(
            (project.root_thread_count, project.last_root_activity_at),
            (2, Some(13))
        );
        core.update_thread(ThreadUpdateParams {
            thread_id: "codex:root".into(),
            title: None,
            archived: Some(true),
            pinned: None,
        })
        .unwrap();
        let project = core.projects().unwrap().pop().unwrap();
        assert_eq!(
            (project.root_thread_count, project.last_root_activity_at),
            (1, Some(13))
        );
    }

    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn settings_add_and_remove_custom_agents_without_restart() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let mut events = core.events.subscribe();
        let command = root.path().join("missing-custom-agent");
        let patch = json!({
            "agents": {
                "codex": {"enabled": false}, "claude": {"enabled": false},
                "devin": {"enabled": false}, "antigravity": {"enabled": false},
                "kiro": {"enabled": false}
            },
            "customAcpAgents": [{"id": "custom", "name": "Custom", "command": command}]
        });
        core.update_settings(SettingsUpdateParams { patch })
            .await
            .unwrap();
        assert!(core.registry().get("custom").is_ok());
        let event = events.recv().await.unwrap();
        assert!(matches!(&*event, ServerEvent::AgentsUpdated { agents }
            if agents.iter().any(|agent| agent.id == "custom")));
        core.update_settings(SettingsUpdateParams {
            patch: json!({"customAcpAgents": []}),
        })
        .await
        .unwrap();
        assert!(core.registry().get("custom").is_err());
        let event = events.recv().await.unwrap();
        assert!(matches!(&*event, ServerEvent::AgentsUpdated { agents }
            if agents.iter().all(|agent| agent.id != "custom")));
    }

    #[cfg(feature = "acp")]
    #[test]
    fn normalize_agent_options_adds_antigravity_turbo_once() {
        let make_mode = || verre_proto::ConfigOption {
            id: "mode".into(),
            name: "Mode".into(),
            description: None,
            category: verre_proto::ConfigCategory::Mode,
            current_value: "auto".into(),
            choices: ["default", "accept-edits", "auto", "plan"]
                .into_iter()
                .map(|value| verre_proto::ConfigChoice {
                    value: value.into(),
                    name: value.into(),
                    description: None,
                    group: None,
                    danger: false,
                })
                .collect(),
        };

        let mut antigravity = vec![make_mode()];
        normalize_agent_options("antigravity", &mut antigravity);
        normalize_agent_options("antigravity", &mut antigravity);
        let turbo_choices: Vec<_> = antigravity[0]
            .choices
            .iter()
            .filter(|choice| choice.value == "turbo")
            .collect();
        assert_eq!(turbo_choices.len(), 1);
        assert!(turbo_choices[0].danger);

        for other in ["devin", "kiro"] {
            let mut options = vec![make_mode()];
            normalize_agent_options(other, &mut options);
            assert!(options[0]
                .choices
                .iter()
                .all(|choice| choice.value != "turbo"));
        }
    }

    #[test]
    fn archive_wakes_on_new_activity_and_returns_archived_ids() {
        let root = tempfile::tempdir().unwrap();
        let project = files::normalize(root.path());
        let cwd = project.to_string_lossy().into_owned();
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let make = |updated_at: i64| {
            summary(
                "claude",
                SessionRecord {
                    native_id: "smart-archive".into(),
                    title: "Smart archive".into(),
                    preview: None,
                    cwd: Some(project.clone()),
                    created_at: Some(10),
                    updated_at,
                    source: ThreadSource::Cli,
                    origin: None,
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal: false,
                },
            )
        };
        let initial = make(100);
        core.store
            .index(
                &initial,
                Some("m1"),
                &crate::links::Projection {
                    messages: vec![crate::links::IndexedMessage {
                        item_id: "m1".into(),
                        text: "needleword".into(),
                    }],
                    prompt: Some("needleword".into()),
                    calls: Vec::new(),
                },
                &initial.title,
            )
            .unwrap();

        let batch = core
            .archive_project_threads(ProjectAddParams { path: cwd.clone() })
            .unwrap();
        assert_eq!(batch.archived_count, 1);
        assert_eq!(batch.archived_thread_ids, vec![initial.id.clone()]);
        assert!(core.overlay(initial.clone()).archived);
        assert!(core
            .threads(ThreadsListParams::default())
            .unwrap()
            .threads
            .is_empty());
        let needle = || {
            core.search(verre_proto::rpc::SearchParams {
                query: "needleword".into(),
                limit: None,
                include_hidden: None,
                include_internal: None,
            })
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.thread.archived)
            .collect::<Vec<_>>()
        };
        assert_eq!(needle(), vec![true]);

        let woken = make(200);
        core.store.mark(&woken, None, "m2", &woken.title).unwrap();
        assert!(!core.overlay(woken.clone()).archived);
        assert_eq!(
            core.threads(ThreadsListParams::default())
                .unwrap()
                .threads
                .len(),
            1
        );
        assert_eq!(needle(), vec![false]);

        let rebatch = core
            .archive_project_threads(ProjectAddParams { path: cwd })
            .unwrap();
        assert_eq!(rebatch.archived_count, 1);
        assert!(core.overlay(woken).archived);
    }

    #[test]
    fn search_follows_list_visibility_and_weights_archived_down() {
        let root = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            files::normalize(&path)
        };
        let project = folder("project");
        let nested = folder("project/nested");
        let shelf = folder("shelf");
        let automated = folder("automated");
        let faint = folder("faint");
        let home = Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, Registry::default());
        let add = |native: &str, cwd: &std::path::PathBuf, internal: bool, text: &str| {
            let thread = summary(
                "claude",
                SessionRecord {
                    native_id: native.into(),
                    title: native.into(),
                    preview: None,
                    cwd: Some(cwd.clone()),
                    created_at: Some(10),
                    updated_at: 100,
                    source: ThreadSource::Cli,
                    origin: None,
                    model: None,
                    resumable: true,
                    parent_native_id: None,
                    internal,
                },
            );
            core.store
                .index(
                    &thread,
                    Some("m"),
                    &crate::links::Projection {
                        messages: vec![crate::links::IndexedMessage {
                            item_id: format!("{native}:m"),
                            text: text.into(),
                        }],
                        prompt: Some(text.into()),
                        calls: Vec::new(),
                    },
                    &thread.title,
                )
                .unwrap();
        };
        let passing = format!("{} needleword", "filler ".repeat(60));
        add("shelved", &shelf, false, "needleword");
        add("top", &project, false, "needleword");
        add("nested", &nested, false, "needleword");
        add("automated", &automated, true, "needleword");
        add("faint", &faint, false, &passing);
        core.archive_project_threads(ProjectAddParams {
            path: shelf.to_string_lossy().into_owned(),
        })
        .unwrap();
        let search = |include_hidden: bool, include_internal: bool| {
            core.search(verre_proto::rpc::SearchParams {
                query: "needleword".into(),
                limit: None,
                include_hidden: Some(include_hidden),
                include_internal: Some(include_internal),
            })
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| (hit.thread.native_id, hit.thread.archived))
            .collect::<Vec<_>>()
        };
        let hit = |native: &str, archived: bool| (native.to_owned(), archived);

        let found = search(false, false);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(
            found[..2].contains(&hit("top", false)) && found[..2].contains(&hit("nested", false))
        );
        assert_eq!(
            found[2..],
            [hit("shelved", true), hit("faint", false)],
            "an archived match ranks below an equal one but above a much weaker one"
        );
        assert!(search(false, true).contains(&hit("automated", false)));

        core.update_project(ProjectUpdateParams {
            path: project.to_string_lossy().into_owned(),
            name: None,
            pinned: None,
            hidden: Some(true),
        })
        .unwrap();
        let found = search(false, false);
        assert!(!found.contains(&hit("top", false)), "{found:?}");
        assert!(found.contains(&hit("nested", false)), "{found:?}");
        assert!(search(true, false).contains(&hit("top", false)));
    }
}
