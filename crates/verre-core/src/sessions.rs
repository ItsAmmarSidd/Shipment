use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, Mutex as AsyncMutex};
use verre_agent_api::{
    AgentError, ItemDraft, Result, Session, SessionEvent, StartRequest, Transcript,
};
use verre_proto::{rpc::*, *};

use crate::{
    bad_request, internal, links::Projection, not_found, now, page_limit, service::CachedOptions,
    Core,
};

const DORMANT_THREADS: usize = 64;
const RETAINED_EVENTS: usize = 256;
const RETAINED_SENDS: usize = 256;
const IDLE_OPTIONS_RETRY: Duration = Duration::from_secs(60);
const IDLE_OPTIONS_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// Option reads for idle threads in progress, and when an agent may be asked again after one
/// failed.
/// An agent, folder, and config epoch its idle options are read for.
type OptionsFor = (String, Option<String>, u64);
/// Backoff key for idle option reads: `(agent_id, model_value)`. `None` tracks the default read.
type RetryFor = (String, Option<String>);

#[derive(Default)]
pub(crate) struct IdleOptionReads {
    waiting: HashMap<OptionsFor, Vec<(Arc<Thread>, ThreadSummary)>>,
    pub(crate) retry: HashMap<RetryFor, (Instant, Duration)>,
}
static NEXT_FAILURE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(crate) struct Sessions(Mutex<HashMap<String, Arc<Thread>>>);

#[derive(Clone, Copy)]
enum Release<'a> {
    Idle(Duration),
    Restart,
    Edit(&'a ThreadRollbackParams),
    Detach { force: bool },
    Shutdown,
}

pub(crate) struct Thread {
    operations: AsyncMutex<()>,
    state: Mutex<Timeline>,
    core: Weak<Core>,
    /// Orders writes of remembered options, so a slower writer never replaces a newer report.
    options_write: Mutex<()>,
    /// Orders listings applied to this thread, so one read from the index earlier cannot land
    /// after a newer one.
    listing: Mutex<()>,
}

/// Options a new session started with, and the key of its agent's cache they belong under.
type StartingOptions = (String, AgentOptionsResult);

struct Timeline {
    summary: ThreadSummary,
    session: Option<Arc<dyn Session>>,
    generation: u64,
    last_activity: Instant,
    last_access: Instant,
    raw_saved_at: Option<Instant>,
    status: ThreadStatus,
    pending: HashMap<String, usize>,
    queue: VecDeque<QueuedMessage>,
    queue_seq: u64,
    accepted_sends: VecDeque<(String, String)>,
    options: Vec<ConfigOption>,
    commands: Vec<SlashCommand>,
    usage: ThreadUsage,
    items: Vec<Item>,
    by_id: HashMap<String, usize>,
    seq: u64,
    events: VecDeque<Arc<ServerEvent>>,
    children: HashMap<String, Vec<String>>,
    native_children: HashMap<String, Vec<String>>,
    native_user_ids: HashMap<String, String>,
    confirmed_turn_ends: HashSet<String>,
    index_dirty: bool,
    /// Set when the agent could not replay the thread's past messages, so the items hold only
    /// what happened since it was opened. The index keeps what it held before and files these
    /// items under this key.
    history_part: Option<String>,
    /// `options` came from the agent's session, or were shown again when it ended, so they beat
    /// any cache.
    options_live: bool,
    /// The session's latest options are not yet remembered for this thread.
    options_dirty: bool,
    /// What the thread showed before its session reported options that offer fewer, or the
    /// options a confirmed turn vouched for. An agent that lost its backend can come up with a
    /// partial list, so such options are held back until vouched for, and later reports are
    /// compared with this until one is remembered. If the session ends first, the thread shows
    /// and remembers these again, with the options the session did show.
    options_before: Option<Vec<ConfigOption>>,
    /// Options of one session generation that are remembered whenever it shows them, even if
    /// they offer fewer than the thread showed before: the agent confirmed a turn while showing
    /// them, or they followed the user's change of model.
    vouched_options: Option<(u64, Vec<ConfigOption>)>,
    /// Saved choices the session could not apply. Those its options still do not offer are
    /// forgotten once the agent confirms a turn.
    unapplied_choices: Vec<(String, String)>,
    /// Options a new session started with that would make the agent's cache forget some. They
    /// are cached under this key once the agent confirms a turn.
    initial_options: Option<StartingOptions>,
    history_reload_needed: bool,
    side_questions: usize,
    /// A live session added items since the timeline was last built from stored history.
    session_items: bool,
}

impl Sessions {
    pub(crate) fn get(&self, id: &str) -> Option<Arc<Thread>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    fn insert(&self, thread: Arc<Thread>) -> Arc<Thread> {
        let id = thread.state.lock().unwrap().summary.id.clone();
        let mut threads = self.0.lock().unwrap();
        let thread = threads.entry(id).or_insert(thread).clone();
        Self::trim(&mut threads);
        thread
    }

    fn trim(threads: &mut HashMap<String, Arc<Thread>>) {
        let mut dormant: Vec<_> = threads
            .iter()
            .filter(|(_, thread)| Arc::strong_count(thread) == 1)
            .filter_map(|(id, thread)| {
                let state = thread.state.lock().unwrap();
                state
                    .session
                    .is_none()
                    .then(|| (state.last_access.max(state.last_activity), id.clone()))
            })
            .collect();
        let evict = dormant.len().saturating_sub(DORMANT_THREADS);
        if evict > 0 {
            dormant.sort_unstable();
            for (_, id) in dormant.into_iter().take(evict) {
                threads.remove(&id);
            }
        }
    }

    pub(crate) async fn maintenance(&self, idle: Option<Duration>) {
        let mut tasks = tokio::task::JoinSet::new();
        for thread in self.snapshot() {
            tasks.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), thread.maintain(idle)).await;
            });
        }
        while tasks.join_next().await.is_some() {}
        Self::trim(&mut self.0.lock().unwrap());
    }

    pub(crate) fn snapshot(&self) -> Vec<Arc<Thread>> {
        self.0.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn has_live(&self, agent_id: &str) -> bool {
        self.0.lock().unwrap().values().any(|thread| {
            let state = thread.state.lock().unwrap();
            state.summary.agent_id == agent_id && state.session.is_some()
        })
    }

    /// Whether any live session runs in `folder` (canonical) or below it.
    pub(crate) fn live_cwd_inside(&self, folder: &Path) -> bool {
        let cwds: Vec<String> = self
            .0
            .lock()
            .unwrap()
            .values()
            .filter_map(|thread| {
                let state = thread.state.lock().unwrap();
                state.session.as_ref()?;
                state.summary.cwd.clone()
            })
            .collect();
        cwds.iter()
            .any(|cwd| crate::workspace::is_inside(Path::new(cwd), folder))
    }
}

impl Core {
    pub async fn open_thread(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
    ) -> Result<ThreadOpenResult> {
        Ok(self.open(id, limit).await?.0)
    }

    pub(crate) async fn open(
        self: &Arc<Self>,
        id: &str,
        limit: Option<u32>,
    ) -> Result<(ThreadOpenResult, Arc<Thread>)> {
        let thread = self.thread(id).await.inspect_err(|error| {
            self.home
                .log(&format!("Opening {id} failed ({:?}): {error}", error.code));
        })?;
        let mut snapshot = thread.snapshot(limit);
        if !snapshot.thread.live && !thread.options_reported() {
            let (cached, from) = self.cached_thread_options(&snapshot.thread);
            if from == CachedOptions::Own || !cached.options.is_empty() {
                snapshot.options = cached.options;
            }
            if from == CachedOptions::Other {
                self.fill_idle_options(&thread, &snapshot.thread);
            }
            if !cached.commands.is_empty() {
                snapshot.commands = cached.commands;
            }
        }
        verre_agent_api::normalize_option_danger(&mut snapshot.options);
        Ok((snapshot, thread))
    }

    /// An idle thread whose agent has no options cached for its model yet (first use, another
    /// model, or after the cache was cleared) reads them the way a new thread does, so its
    /// composer shows the model and the choices that go with it before the session resumes. Only
    /// agents whose read is passive qualify: browsing history must not start an agent process or
    /// run the user's hooks. Threads of one agent and folder share one read, and after a failed
    /// read the agent is left alone for a while.
    fn fill_idle_options(self: &Arc<Self>, thread: &Arc<Thread>, summary: &ThreadSummary) {
        let Ok(agent) = self.registry().get(&summary.agent_id) else {
            return;
        };
        if !summary.resumable || !agent.options_are_passive() {
            return;
        }
        let cwd = summary.cwd.clone().filter(|cwd| Path::new(cwd).is_dir());
        let epoch = self.agent_config_epoch(&summary.agent_id);
        let key = (summary.agent_id.clone(), cwd.clone(), epoch);
        let default_retry_key = (summary.agent_id.clone(), None);
        {
            let mut reads = self.idle_options.lock().unwrap();
            if reads
                .retry
                .get(&default_retry_key)
                .is_some_and(|(at, _)| Instant::now() < *at)
            {
                return;
            }
            if let Some(waiting) = reads.waiting.get_mut(&key) {
                waiting.push((thread.clone(), summary.clone()));
                return;
            }
            reads
                .waiting
                .insert(key.clone(), vec![(thread.clone(), summary.clone())]);
        }
        let core = self.clone();
        let summary = summary.clone();
        tokio::spawn(async move {
            let record_backoff = |retry_key: RetryFor, ok: bool| {
                // Check config epoch before acquiring `idle_options` to keep lock ordering single-directional.
                if core.agent_config_epoch(&summary.agent_id) != epoch {
                    return;
                }
                let mut reads = core.idle_options.lock().unwrap();
                if ok {
                    reads.retry.remove(&retry_key);
                } else {
                    let delay = reads
                        .retry
                        .get(&retry_key)
                        .map_or(IDLE_OPTIONS_RETRY, |(_, delay)| {
                            (*delay * 2).min(IDLE_OPTIONS_RETRY_MAX)
                        });
                    reads
                        .retry
                        .insert(retry_key, (Instant::now() + delay, delay));
                }
            };
            let read = |selected: Option<BTreeMap<String, String>>| {
                core.agent_options(AgentOptionsParams {
                    agent_id: summary.agent_id.clone(),
                    cwd: cwd.clone(),
                    selected,
                    prepare: None,
                })
            };
            let result = read(None).await;
            record_backoff((summary.agent_id.clone(), None), result.is_ok());
            // Choices such as effort depend on the model, so each waiting thread's own model is
            // read too, including those of threads that join while the reads run.
            let model = result.as_ref().ok().and_then(|defaults| {
                defaults
                    .options
                    .iter()
                    .find(|option| option.category == ConfigCategory::Model)
                    .cloned()
            });
            let mut asked = BTreeSet::new();
            let waiting = loop {
                let models = {
                    let mut reads = core.idle_options.lock().unwrap();
                    let now = Instant::now();
                    let models: BTreeSet<_> = model
                        .iter()
                        .flat_map(|option| {
                            reads
                                .waiting
                                .get(&key)
                                .into_iter()
                                .flatten()
                                .filter_map(|(_, summary)| {
                                    core.home
                                        .read_state(|state| {
                                            state.threads.get(&summary.id).and_then(|overlay| {
                                                overlay.options.get(&option.id).cloned()
                                            })
                                        })
                                        .or_else(|| summary.model.clone())
                                })
                                .filter(|model| {
                                    model != &option.current_value
                                        && option
                                            .choices
                                            .iter()
                                            .any(|choice| &choice.value == model)
                                        && !reads
                                            .retry
                                            .get(&(summary.agent_id.clone(), Some(model.clone())))
                                            .is_some_and(|(at, _)| now < *at)
                                })
                                .map(|model| (option.id.clone(), model))
                        })
                        .filter(|choice| !asked.contains(choice))
                        .collect();
                    if models.is_empty() {
                        break reads.waiting.remove(&key).unwrap_or_default();
                    }
                    models
                };
                for (id, value) in models {
                    let ok = read(Some(BTreeMap::from([(id.clone(), value.clone())])))
                        .await
                        .is_ok();
                    record_backoff((summary.agent_id.clone(), Some(value.clone())), ok);
                    asked.insert((id, value));
                }
            };
            if result.is_ok() && core.agent_config_epoch(&summary.agent_id) == epoch {
                for (thread, summary) in waiting {
                    let (cached, from) = core.cached_thread_options(&summary);
                    if from != CachedOptions::Own {
                        thread.show_idle_options(&core, cached);
                    }
                }
            }
        });
    }
    pub(crate) async fn thread(self: &Arc<Self>, id: &str) -> Result<Arc<Thread>> {
        if let Some(thread) = self.sessions.get(id) {
            if thread.history_reload_needed() {
                thread.retry_history_reload().await?;
            }
            return Ok(thread);
        }
        let (agent_id, native_id) = split_id(id)?;
        let registry = self.registry();
        let agent = registry.get(agent_id)?;
        let indexed = self.store.get(id)?;
        let unknown = indexed.is_none();
        let summary = indexed.unwrap_or_else(|| {
            let mut summary = new_summary(agent_id, native_id, native_id.into(), None);
            summary.source = ThreadSource::Unknown;
            summary
        });
        let (transcript, became_read_only) = self
            .user_agent_call_on(&registry, agent_id, || {
                self.read_history_for_view(&agent, &summary, !unknown)
            })
            .await?;
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary);
        state.options = cached.options;
        state.commands = cached.commands;
        state.set_children(self.store.children(id)?);
        if became_read_only {
            state.summary.resumable = false;
        } else if unknown && !matches!(agent_id, "claude" | "codex") {
            state.summary.resumable = self.agent_info(agent_id).await?.capabilities.resume;
        }
        if transcript
            .items
            .iter()
            .any(|draft| draft.id == crate::history::HISTORY_UNAVAILABLE)
        {
            state.history_part = Some(format!("part:{}", now()));
        }
        for draft in transcript.items {
            state.item(draft);
        }
        state.merge_history_usage(transcript.usage);
        state.update_status();
        let read_only_summary = became_read_only.then(|| state.summary.clone());
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(Arc::clone(&candidate));
        if Arc::ptr_eq(&thread, &candidate) {
            if let Some(updated) = read_only_summary {
                self.thread_changed(updated);
            } else {
                thread.refresh_listing();
            }
        }
        Ok(thread)
    }

    pub(crate) async fn start(
        self: &Arc<Self>,
        params: ThreadStartParams,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        self.check_agent_enabled(&params.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&params.agent_id)?;
        let title: String = params
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => Some(
                    text.trim()
                        .lines()
                        .next()
                        .unwrap()
                        .chars()
                        .take(100)
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_else(|| "New thread".into());
        let cwd = if params.cwd.trim().is_empty() {
            self.home.create_scratch_dir(&title)?
        } else {
            crate::files::directory(Path::new(&params.cwd))?
        };
        let (sink, events) = mpsc::unbounded_channel();
        let session = self
            .user_agent_call_on(&registry, &params.agent_id, || {
                agent.start(
                    StartRequest {
                        cwd: cwd.clone(),
                        content: params.content.clone(),
                        options: params.options.clone(),
                    },
                    sink.clone(),
                )
            })
            .await?;
        drop(sink);
        if session.native_id().is_empty() {
            session.detach().await;
            return Err(internal("Agent returned an empty native session id"));
        }
        let mut summary = new_summary(
            &params.agent_id,
            session.native_id(),
            title,
            Some(cwd.to_string_lossy().into_owned()),
        );
        summary.live = true;
        summary.status = ThreadStatus::Running;
        if let Err(error) = self.home.change_state(|state| {
            let overlay = state.threads.entry(summary.id.clone()).or_default();
            overlay.created_here = true;
            if !params.options.is_empty() {
                overlay.options = params.options.clone();
            }
        }) {
            self.home
                .log(&format!("Could not save thread choices: {error}"));
        }
        let mut initial_options = None;
        let mut options_before = None;
        if let Some(options) = session.initial_options() {
            match self
                .remember_initial_options(&params.agent_id, &cwd, options)
                .await
            {
                Ok(held) => {
                    if let Some((key, options, cached)) = held {
                        initial_options = Some((key, options));
                        options_before = Some(cached);
                    }
                }
                Err(error) => self
                    .home
                    .log(&format!("Could not cache new session options: {error}")),
            }
        }
        let (cached, _) = self.cached_thread_options(&summary);
        let mut state = Timeline::new(summary.clone());
        state.initial_options = initial_options;
        state.options_before = options_before;
        match session.current_options() {
            Some(options) => {
                if params
                    .options
                    .iter()
                    .any(|(id, value)| shows_model(&options, id, value))
                {
                    state.vouched_options = Some((state.generation, options.clone()));
                }
                state.set_options(&options);
            }
            None => state.show_options(&cached.options),
        }
        state.commands = cached.commands;
        state.session = Some(session.clone());
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, events);
        Ok((self.overlay(summary), thread))
    }

    pub(crate) async fn fork_thread(
        self: &Arc<Self>,
        params: ThreadForkParams,
    ) -> Result<(ThreadSummary, Arc<Thread>)> {
        let source = self.thread(&params.thread_id).await?;
        let (source_summary, source_items, source_commands) = {
            let state = source.state.lock().unwrap();
            if state.active() || !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Wait for the current turn to finish before forking",
                ));
            }
            (
                state.summary.clone(),
                state.items.clone(),
                state.commands.clone(),
            )
        };
        if !source_summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        self.check_agent_enabled(&source_summary.agent_id)?;
        let registry = self.registry();
        let agent = registry.get(&source_summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let session = self
            .user_agent_call_on(&registry, &source_summary.agent_id, || {
                agent.fork(
                    &source_summary.native_id,
                    source_summary.cwd.as_deref().map(Path::new),
                    params.turn_id.as_deref(),
                    sink.clone(),
                )
            })
            .await?;
        drop(sink);
        if session.native_id().is_empty() || session.native_id() == source_summary.native_id {
            session.detach().await;
            return Err(internal("Agent returned an invalid forked session id"));
        }
        let mut summary = new_summary(
            &source_summary.agent_id,
            session.native_id(),
            source_summary.title.clone(),
            source_summary.cwd.clone(),
        );
        summary.model.clone_from(&source_summary.model);
        summary.live = true;
        summary.status = ThreadStatus::Idle;
        self.remember_created_here(&summary.id);
        let native_items = self
            .read_history_items(&agent, &summary)
            .await
            .map(|transcript| transcript.items)
            .unwrap_or_default();
        let mut state = Timeline::new(summary.clone());
        let (cached, _) = self.cached_thread_options(&summary);
        match session.current_options() {
            Some(options) => state.set_options(&options),
            None => state.show_options(&cached.options),
        }
        state.commands = if !source_commands.is_empty() {
            source_commands
        } else {
            cached.commands
        };
        if !native_items.is_empty() {
            for draft in native_items {
                state.item(draft);
            }
        } else {
            let cut = params.turn_id.as_deref();
            for item in source_items {
                let stop = cut.is_some_and(|target| {
                    matches!(item.kind, ItemKind::TurnEnd { .. })
                        && item.turn_id.as_deref() == Some(target)
                });
                state.item(ItemDraft {
                    id: item.id,
                    ts: item.ts,
                    turn_id: item.turn_id,
                    kind: item.kind,
                });
                if stop {
                    break;
                }
            }
        }
        state.session = Some(session.clone());
        state.update_status();
        let summary = state.summary.clone();
        let candidate = Arc::new(Thread::new(self, state));
        let thread = self.sessions.insert(candidate.clone());
        if !Arc::ptr_eq(&thread, &candidate) {
            session.detach().await;
            return Err(internal("Agent reused a known native session id"));
        }
        self.thread_changed(summary.clone());
        self.publish_projects();
        thread.remember_options(self);
        thread.listen(0, events);
        Ok((self.overlay(summary), thread))
    }
}

struct SideQuestion<'thread>(&'thread Thread);

impl Drop for SideQuestion<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.side_questions -= 1;
        state.last_activity = Instant::now();
    }
}

impl Thread {
    pub(crate) fn events_after(&self, seq: u64) -> Option<Vec<Arc<ServerEvent>>> {
        let state = self.state.lock().unwrap();
        let count = state.seq.saturating_sub(seq) as usize;
        let start = state.events.len().checked_sub(count)?;
        Some(state.events.iter().skip(start).cloned().collect())
    }

    fn new(core: &Arc<Core>, state: Timeline) -> Self {
        Self {
            operations: AsyncMutex::new(()),
            state: Mutex::new(state),
            core: Arc::downgrade(core),
            options_write: Mutex::new(()),
            listing: Mutex::new(()),
        }
    }

    fn core(&self) -> Arc<Core> {
        self.core
            .upgrade()
            .expect("core outlives thread operations")
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.lock().unwrap().session.is_some()
    }

    /// This thread's options came from its session during this run, so they beat any cache.
    pub(crate) fn options_reported(&self) -> bool {
        self.state.lock().unwrap().options_live
    }

    /// Shows cached options and commands on a thread that has none, unless its session attached
    /// or reported its own in the meantime.
    fn show_idle_options(&self, core: &Core, cached: AgentOptionsResult) {
        let mut state = self.state.lock().unwrap();
        if state.session.is_some() || state.options_live {
            return;
        }
        if !cached.options.is_empty() {
            let mut options = cached.options;
            verre_agent_api::normalize_option_danger(&mut options);
            if state.options != options {
                state.options.clone_from(&options);
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        if state.commands.is_empty() && !cached.commands.is_empty() {
            state.commands.clone_from(&cached.commands);
            state.emit(
                core,
                ThreadEvent::Commands {
                    commands: cached.commands,
                },
            );
        }
    }

    pub(crate) fn updated_at(&self) -> i64 {
        self.state.lock().unwrap().summary.updated_at
    }

    pub(crate) fn history_reload_needed(&self) -> bool {
        self.state.lock().unwrap().history_reload_needed
    }

    pub(crate) fn live_overlay_into(&self, summary: &mut ThreadSummary) {
        let state = self.state.lock().unwrap();
        let live = &state.summary;
        if state.session.is_some() || live.status != ThreadStatus::Idle {
            summary.live = live.live;
            summary.status = live.status;
            summary
                .unseen_failure_id
                .clone_from(&live.unseen_failure_id);
            if live.model.is_some() {
                summary.model.clone_from(&live.model);
            }
            summary.updated_at = summary.updated_at.max(live.updated_at);
        }
    }

    /// The thread's projection when it changed, and the key its items are filed under when they
    /// cover only part of the thread.
    pub(crate) fn take_projection(&self) -> Option<(ThreadSummary, Projection, Option<String>)> {
        let mut state = self.state.lock().unwrap();
        if !std::mem::take(&mut state.index_dirty) {
            return None;
        }
        let projection = Projection::from_items(
            &state.summary,
            state.items.iter().map(|item| {
                (
                    item.id.as_str(),
                    &item.kind,
                    item.ts,
                    item.turn_id.as_deref(),
                )
            }),
            Some(&state.native_children),
        );
        Some((
            state.summary.clone(),
            projection,
            state.history_part.clone(),
        ))
    }

    pub(crate) fn refresh_history(&self, mut summary: ThreadSummary, transcript: Transcript) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if state.session.is_some()
            || state.index_dirty
            || state.history_reload_needed
            || state.store_behind(&transcript)
        {
            return;
        }
        state.set_children(children);
        if summary.created_at.is_none() {
            summary.created_at = state.summary.created_at;
        }
        let old = state.summary.clone();
        let usage_before = state.usage.clone();
        state.status = summary.status;
        summary.unseen_failure_id.clone_from(&old.unseen_failure_id);
        state.summary = summary;
        if (transcript.store_ids && state.session_items)
            || (state.history_part.is_some() && !transcript.items.is_empty())
        {
            state.rebuild(transcript);
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
            return;
        }
        for event in state.merge_history(transcript.items) {
            state.emit(&core, event);
        }
        state.merge_history_usage(transcript.usage);
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_status();
        if state.summary != old {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
    }

    /// Applies what the index now lists for this thread when its transcript is not reread:
    /// links, archive and hidden state, and, while no session is attached, whether it can be
    /// continued. Without the last one a thread opened while the agent called it read-only would
    /// keep refusing to send after the list and the client had recovered. The row is read here
    /// rather than taken from the caller, so a listing published late cannot undo a newer one.
    pub(crate) fn refresh_listing(&self) {
        let _listing = self.listing.lock().unwrap();
        let id = self.state.lock().unwrap().summary.id.clone();
        if let Ok(Some(listed)) = self.core().store.get(&id) {
            self.apply_listing(&listed);
        }
    }

    fn apply_listing(&self, summary: &ThreadSummary) {
        let core = self.core();
        let Ok(children) = core.store.children(&summary.id) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        let resumable = if state.session.is_some() {
            state.summary.resumable
        } else {
            summary.resumable
        };
        let summary_changed = state.summary.parent != summary.parent
            || state.summary.child_count != summary.child_count
            || state.summary.internal != summary.internal
            || state.summary.archived != summary.archived
            || state.summary.resumable != resumable;
        state.summary.archived = summary.archived;
        state.summary.parent.clone_from(&summary.parent);
        state.summary.child_count = summary.child_count;
        state.summary.internal = summary.internal;
        state.summary.resumable = resumable;
        if summary_changed {
            let thread = core.overlay(state.summary.clone());
            state.emit(&core, ThreadEvent::Summary { thread });
        }
        let previous = std::mem::take(&mut state.children);
        state.set_children(children);
        if previous == state.children {
            return;
        }
        let Timeline {
            items, children, ..
        } = &mut *state;
        let updated: Vec<_> = items
            .iter_mut()
            .filter_map(|item| {
                let ItemKind::ToolCall(call) = &mut item.kind else {
                    return None;
                };
                let current = children
                    .get(&call.call_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if current == call.child_thread_ids {
                    return None;
                }
                call.child_thread_ids = current.to_vec();
                Some(item.clone())
            })
            .collect();
        for item in updated {
            state.emit(&core, ThreadEvent::ItemUpdated { item });
        }
    }

    pub(crate) fn snapshot(&self, limit: Option<u32>) -> ThreadOpenResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        let page = state.page(state.items.len(), limit);
        ThreadOpenResult {
            thread: self.core().overlay(state.summary.clone()),
            items: page.items,
            has_more: page.has_more,
            seq: state.seq,
            options: state.options.clone(),
            commands: state.commands.clone(),
            usage: state.usage.clone(),
            queue: state.queue.iter().cloned().collect(),
        }
    }

    pub(crate) fn items(&self, before: u64, limit: Option<u32>) -> ThreadItemsResult {
        let mut state = self.state.lock().unwrap();
        state.last_access = Instant::now();
        state.page(
            state.items.partition_point(|item| item.ordinal < before),
            limit,
        )
    }

    pub(crate) fn find(&self, query: &str) -> ThreadFindResult {
        let needle = query.to_lowercase();
        if needle.trim().is_empty() {
            return ThreadFindResult {
                matches: Vec::new(),
            };
        }
        let messages: Vec<_> = {
            let state = self.state.lock().unwrap();
            state
                .items
                .iter()
                .filter_map(|item| {
                    let text = match &item.kind {
                        ItemKind::UserMessage { content } => content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        ItemKind::AgentMessage { text, .. } => text.clone(),
                        _ => return None,
                    };
                    Some((item.id.clone(), item.ordinal, text))
                })
                .collect()
        };
        let matches = messages
            .into_iter()
            .filter_map(|(item_id, ordinal, text)| {
                let count = text.to_lowercase().matches(&needle).count();
                (count > 0).then_some(ThreadFindMatch {
                    item_id,
                    ordinal,
                    count: count as u32,
                })
            })
            .collect();
        ThreadFindResult { matches }
    }

    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        self.state.lock().unwrap().turns()
    }

    fn listen(
        self: &Arc<Self>,
        generation: u64,
        mut events: mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        let thread = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(thread) = thread.upgrade() else {
                    return;
                };
                if event == SessionEvent::AuthRequired {
                    let id = {
                        let state = thread.state.lock().unwrap();
                        if state.generation != generation || state.session.is_none() {
                            return;
                        }
                        state.summary.agent_id.clone()
                    };
                    if let Some(core) = thread.core.upgrade() {
                        core.set_agent_auth(&id, AuthState::Required).await;
                    }
                    continue;
                }
                if thread.core.upgrade().is_none() || !thread.handle(generation, event) {
                    return;
                }
                if thread.ready_to_send() {
                    let thread = thread.clone();
                    tokio::spawn(async move { thread.send_queued().await });
                }
            }
            if let Some(thread) = thread.upgrade() {
                if thread.core.upgrade().is_some() {
                    thread.handle(generation, SessionEvent::Closed { error: None });
                }
            }
        });
    }

    fn handle(&self, generation: u64, event: SessionEvent) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        if state.generation != generation || state.session.is_none() {
            return false;
        }
        state.last_activity = Instant::now();
        let before = state.summary.clone();
        let status_before = state.status;
        let usage_before = state.usage.clone();
        let mut closed_session = None;
        let mut bump_updated = true;
        let event = match event {
            SessionEvent::TurnConfirmed { end_item_id } => {
                if !state.confirm_turn_end(end_item_id) {
                    return true;
                }
                core.publish(ServerEvent::ThreadCompleted {
                    thread: core.overlay(state.summary.clone()),
                });
                core.push_thread(&state.summary, crate::push::PushKind::Finished);
                let initial = state.vouch_confirmed(generation);
                drop(state);
                self.turn_confirmed(&core, generation, initial);
                return true;
            }
            SessionEvent::Item(draft) => {
                state.session_items = true;
                state.index_dirty |= matches!(
                    draft.kind,
                    ItemKind::UserMessage { .. }
                        | ItemKind::AgentMessage { .. }
                        | ItemKind::ToolCall(_)
                        | ItemKind::TurnEnd { .. }
                );
                if matches!(
                    draft.kind,
                    ItemKind::TurnEnd {
                        stop_reason: StopReason::Cancelled,
                        ..
                    }
                ) {
                    state.cancel_pending(&core, |item| {
                        item.turn_id.is_none() || item.turn_id == draft.turn_id
                    });
                }
                Some(state.item(draft))
            }
            SessionEvent::TextDelta { item_id, delta } => {
                state.index_dirty = true;
                state.delta(item_id, delta)
            }
            SessionEvent::UserMessageAlias { item_id, native_id } => {
                state.native_user_ids.insert(item_id, native_id);
                None
            }
            SessionEvent::Status(status) => {
                state.status = status;
                None
            }
            SessionEvent::ToolOutcome {
                call_id,
                status,
                exit_code,
            } => state.settle_tool(&call_id, status, exit_code),
            SessionEvent::Title(title) => {
                state.summary.title = title;
                state.summary.internal = crate::storage::classified(&state.summary);
                None
            }
            SessionEvent::Model(model) => {
                state.summary.model = model;
                None
            }
            SessionEvent::Options(options) => {
                if state.options_live && state.options == options {
                    return true;
                }
                let changed = state.options != options;
                state.set_options(&options);
                changed.then_some(ThreadEvent::Options { options })
            }
            SessionEvent::Commands(commands) => {
                state.commands.clone_from(&commands);
                Some(ThreadEvent::Commands { commands })
            }
            SessionEvent::Usage(usage) => {
                if !usage.rate_limits.is_empty() {
                    core.record_agent_rate_limits(
                        &state.summary.agent_id,
                        usage.rate_limits.clone(),
                    );
                }
                state.usage = usage;
                None
            }
            SessionEvent::AuthRequired => None,
            SessionEvent::Closed { error } => {
                let was_active =
                    state.active() || !state.pending.is_empty() || !state.queue.is_empty();
                let shutting_down = core.is_shutting_down();
                closed_session = state.session.take();
                state.summary.live = false;
                state.generation += 1;
                if !state.queue.is_empty() {
                    state.queue.clear();
                    state.emit(
                        &core,
                        ThreadEvent::Queue {
                            messages: Vec::new(),
                        },
                    );
                }
                state.cancel_pending(&core, |_| true);
                if error.is_some() && was_active && !shutting_down {
                    state.status = ThreadStatus::Error;
                    error.map(|text| state.notice(text))
                } else {
                    if let Some(text) = &error {
                        core.home
                            .log(&format!("Idle session {} closed: {text}", state.summary.id));
                    }
                    state.status = ThreadStatus::Idle;
                    bump_updated = false;
                    None
                }
            }
        };
        if let Some(event) = event {
            state.emit(&core, event);
        }
        if state.usage != usage_before {
            let usage = state.usage.clone();
            state.emit(&core, ThreadEvent::Usage { usage });
        }
        state.update_live_status(status_before);
        if before != state.summary {
            if bump_updated {
                state.changed(&core);
            } else {
                state.changed_without_bump(&core);
            }
        }
        let still_live = state.session.is_some();
        if let Some(session) = closed_session {
            self.persist_log(&core, &state.summary.id, &session);
        }
        drop(state);
        self.remember_options(&core);
        still_live
    }

    async fn attach(self: &Arc<Self>, change: Option<(&str, &str)>) -> Result<Arc<dyn Session>> {
        let summary = {
            let state = self.state.lock().unwrap();
            if let Some(session) = &state.session {
                let Some((id, _)) = change else {
                    return Ok(session.clone());
                };
                if !state.can_release_idle(Duration::ZERO) {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        format!("Wait for the current turn to finish before changing {id}"),
                    ));
                }
            }
            state.summary.clone()
        };
        if change.is_some() && self.background_processes() > 0 {
            return Err(AgentError::new(
                ErrorCode::BackgroundWork,
                "Wait for the agent's background processes before restarting the session",
            ));
        }
        if !summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let (sink, events) = mpsc::unbounded_channel();
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if change.is_some_and(|(id, _)| agent.resume_option_requires_detach(id)) {
            self.release(Release::Restart).await?;
        }
        let mut saved = core.home.read_state(|state| {
            state
                .threads
                .get(&summary.id)
                .map(|overlay| overlay.options.clone())
                .unwrap_or_default()
        });
        if summary.agent_id == "codex" && saved.contains_key("permissions") {
            saved.remove("sandbox");
        }
        if let Some((id, value)) = change {
            remove_incompatible_option(&summary.id, &mut saved, id);
            saved.insert(id.to_owned(), value.to_owned());
        }
        let chosen = saved.clone();
        let (launch, mut choices): (Vec<_>, Vec<_>) = saved
            .into_iter()
            .partition(|(id, _)| agent.resume_option_at_launch(id));
        let launch: BTreeMap<_, _> = launch.into_iter().collect();
        let result = core
            .user_agent_call_on(&registry, &summary.agent_id, || {
                agent.attach_with_options(
                    &summary.native_id,
                    summary.cwd.as_deref().map(Path::new),
                    launch.clone(),
                    sink.clone(),
                )
            })
            .await;
        if let Err(error) = &result {
            if change.is_none() && error.code == ErrorCode::NotResumable {
                let mut state = self.state.lock().unwrap();
                state.summary.resumable = false;
                state.changed(&core);
            }
        }
        let session = result?;
        if session.native_id() != summary.native_id {
            session.detach().await;
            return Err(internal("Agent attached to a different native session"));
        }
        let requested_options = if let Some((id, value)) = change {
            let options = session.current_options().unwrap_or_default();
            if !options
                .iter()
                .any(|option| option.id == id && option.current_value == value)
            {
                session.detach().await;
                return Err(bad_request(format!("Agent did not apply {id}={value}")));
            }
            if let Err(error) = Self::save_option(&core, &summary.id, id, value) {
                session.detach().await;
                return Err(error);
            }
            Some(options)
        } else {
            None
        };
        choices.sort_by_key(|(id, _)| match id.as_str() {
            "model" => 0,
            "mode" | "permissions" | "approvalPolicy" | "sandbox" => 1,
            _ => 2,
        });
        let mut restored = None;
        let mut stale = Vec::new();
        for (id, value) in choices {
            match core
                .user_agent_call_on(&registry, &summary.agent_id, || {
                    session.set_option(&id, &value)
                })
                .await
            {
                Ok(options) => restored = Some(options),
                Err(error) => {
                    core.home.log(&format!(
                        "Skipping unavailable saved option {id}={value} on {}: {error}",
                        summary.id
                    ));
                    stale.push((id, value));
                }
            }
        }
        if !stale.is_empty() {
            let note = stale
                .iter()
                .map(|(id, value)| format!("{id}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut state = self.state.lock().unwrap();
            let event = state.info_notice(format!(
                "Skipped unavailable saved options on resume: {note}"
            ));
            state.emit(&core, event);
        }
        let vouched = restored
            .clone()
            .or_else(|| session.current_options())
            .filter(|options| {
                chosen
                    .iter()
                    .any(|(id, value)| shows_model(options, id, value))
            });
        if let Some(options) = restored {
            let _ = sink.send(SessionEvent::Options(options));
        }
        drop(sink);
        let previous = {
            let mut state = self.state.lock().unwrap();
            let previous = state.session.replace(session.clone());
            if let Some(previous) = &previous {
                state.generation += 1;
                self.persist_log(&core, &summary.id, previous);
            }
            state.unapplied_choices = stale;
            state.initial_options = None;
            let generation = state.generation;
            state.vouched_options = vouched.map(|options| (generation, options));
            if let Some(options) = requested_options {
                state.set_options(&options);
                state.emit(&core, ThreadEvent::Options { options });
            }
            state.summary.live = true;
            state.last_activity = Instant::now();
            state.raw_saved_at = None;
            state.changed(&core);
            self.listen(state.generation, events);
            previous
        };
        self.remember_options(&core);
        if let Some(previous) = previous {
            previous.detach().await;
        }
        Ok(session)
    }

    pub(crate) async fn confirm_send(&self, key: &(String, String)) -> bool {
        let _operation = self.operations.lock().await;
        self.state.lock().unwrap().accepted_sends.contains(key)
    }

    pub(crate) async fn send(
        self: &Arc<Self>,
        content: Vec<ContentBlock>,
        attempt: Option<(String, String)>,
    ) -> Result<bool> {
        let _operation = self.operations.lock().await;
        if attempt
            .as_ref()
            .is_some_and(|key| self.state.lock().unwrap().accepted_sends.contains(key))
        {
            return Ok(false);
        }
        let core = self.core();
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        let steer = core
            .agent_info(&agent_id)
            .await?
            .capabilities
            .mid_turn_input;
        {
            let mut state = self.state.lock().unwrap();
            let awaiting_input = !state.pending.is_empty();
            let queue = state.session.as_ref().is_some_and(|session| {
                !state.queue.is_empty()
                    || ((state.active() || awaiting_input)
                        && !(steer && session.can_send_during_turn(&content, awaiting_input)))
            });
            if queue {
                if state.queue.len() >= 32 {
                    return Err(AgentError::new(
                        ErrorCode::Busy,
                        "Thread input queue is full",
                    ));
                }
                state.queue_seq += 1;
                let id = format!("q:{}", state.queue_seq);
                state.queue.push_back(QueuedMessage { id, content });
                state.record_send(attempt);
                let messages = state.queue.iter().cloned().collect();
                state.emit(&core, ThreadEvent::Queue { messages });
                return Ok(true);
            }
        }
        let session = self.attach(None).await?;
        self.send_now(&core, session, content).await?;
        self.state.lock().unwrap().record_send(attempt);
        Ok(true)
    }

    async fn send_now(
        &self,
        core: &Core,
        session: Arc<dyn Session>,
        content: Vec<ContentBlock>,
    ) -> Result<()> {
        let (generation, was_active) = {
            let mut state = self.state.lock().unwrap();
            state.last_activity = Instant::now();
            let was_active = state.active();
            state.status = ThreadStatus::Running;
            state.update_status();
            state.changed(core);
            (state.generation, was_active)
        };
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        if let Err(error) = core
            .user_agent_call(&agent_id, || session.send(content.clone()))
            .await
        {
            let agent_id = {
                let mut state = self.state.lock().unwrap();
                if generation == state.generation {
                    let status_before = state.status;
                    if !was_active && state.status == ThreadStatus::Running {
                        state.status = ThreadStatus::Error;
                    }
                    let notice = state.notice(error.message.clone());
                    state.emit(core, notice);
                    state.update_live_status(status_before);
                    state.changed(core);
                }
                state.summary.agent_id.clone()
            };
            return core.auth_result(&agent_id, Err(error)).await;
        }
        Ok(())
    }

    fn ready_to_send(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.session.is_some() && !state.active() && !state.queue.is_empty()
    }

    async fn send_queued(&self) {
        let _operation = self.operations.lock().await;
        let Some(core) = self.core.upgrade() else {
            return;
        };
        loop {
            let (session, content) = {
                let mut state = self.state.lock().unwrap();
                if state.active() || state.queue.is_empty() {
                    return;
                }
                let Some(session) = state.session.clone() else {
                    return;
                };
                let queued = state.queue.pop_front().unwrap();
                let messages = state.queue.iter().cloned().collect();
                state.emit(&core, ThreadEvent::Queue { messages });
                (session, queued.content)
            };
            if self.send_now(&core, session, content).await.is_ok() {
                return;
            }
        }
    }

    pub(crate) fn cancel_queued(&self, queue_id: &str) -> Option<QueuedMessage> {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let index = state.queue.iter().position(|entry| entry.id == queue_id)?;
        let cancelled = state.queue.remove(index)?;
        let messages = state.queue.iter().cloned().collect();
        state.emit(&core, ThreadEvent::Queue { messages });
        Some(cancelled)
    }

    pub(crate) async fn interrupt(&self) -> Result<()> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        let session = {
            let mut state = self.state.lock().unwrap();
            if !state.queue.is_empty() {
                state.queue.clear();
                state.emit(
                    &core,
                    ThreadEvent::Queue {
                        messages: Vec::new(),
                    },
                );
            }
            state.session.clone()
        };
        if let Some(session) = session {
            session.interrupt().await?;
        }
        Ok(())
    }

    pub(crate) async fn set_option(
        self: &Arc<Self>,
        params: ThreadSetOptionParams,
    ) -> Result<OptionsResult> {
        let _operation = self.operations.lock().await;
        let core = self.core();
        let (agent_id, live) = {
            let state = self.state.lock().unwrap();
            (state.summary.agent_id.clone(), state.session.is_some())
        };
        let registry = core.registry();
        let agent = registry.get(&agent_id)?;
        if !agent.resume_option_requires_detach(&params.option_id)
            && (live || !agent.resume_option_at_launch(&params.option_id))
        {
            let session = self.attach(None).await?;
            let generation = self.state.lock().unwrap().generation;
            let result = core
                .user_agent_call_on(&registry, &agent_id, || {
                    session.set_option(&params.option_id, &params.value)
                })
                .await;
            match result {
                Ok(options) => {
                    {
                        let _write = self.options_write.lock().unwrap();
                        Self::save_option(
                            &core,
                            &params.thread_id,
                            &params.option_id,
                            &params.value,
                        )?;
                        let mut state = self.state.lock().unwrap();
                        state
                            .unapplied_choices
                            .retain(|(id, _)| id != &params.option_id);
                        if state.generation == generation
                            && shows_model(&options, &params.option_id, &params.value)
                        {
                            state.vouched_options = Some((generation, options.clone()));
                        }
                    }
                    if !self.handle(generation, SessionEvent::Options(options.clone())) {
                        let options = self.state.lock().unwrap().options.clone();
                        return Ok(OptionsResult { options });
                    }
                    self.remember_options(&core);
                    return Ok(OptionsResult { options });
                }
                Err(error) if agent.retry_option_on_resume(&params.option_id, &error) => {}
                Err(error) => return Err(error),
            }
        }
        self.attach(Some((&params.option_id, &params.value)))
            .await?;
        let options = self.state.lock().unwrap().options.clone();
        Ok(OptionsResult { options })
    }

    /// Applies what a confirmed turn settles beyond the thread's own options: saved choices its
    /// session could not apply and does not offer are forgotten, and the options it started with
    /// are cached for its agent. Then the options it vouched for are remembered. Unapplied
    /// choices are taken under `options_write`, so a choice the user saves again meanwhile stays.
    fn turn_confirmed(&self, core: &Core, generation: u64, initial: Option<StartingOptions>) {
        {
            let _write = self.options_write.lock().unwrap();
            let (id, forget) = {
                let mut state = self.state.lock().unwrap();
                let confirmed = state
                    .vouched_options
                    .as_ref()
                    .filter(|(vouched, _)| *vouched == generation && state.generation == generation)
                    .map(|(_, options)| options.clone());
                let mut forget = Vec::new();
                if let Some(options) = confirmed {
                    forget = std::mem::take(&mut state.unapplied_choices);
                    forget.retain(|(id, value)| !offers_choice(&options, id, value));
                }
                (state.summary.id.clone(), forget)
            };
            if !forget.is_empty() {
                let forgotten = core.home.change_state(|state| {
                    if let Some(overlay) = state.threads.get_mut(&id) {
                        for (key, value) in &forget {
                            if overlay.options.get(key) == Some(value) {
                                overlay.options.remove(key);
                            }
                        }
                    }
                });
                if let Err(error) = forgotten {
                    core.home.log(&format!(
                        "Could not forget unavailable choices of {id}: {error}"
                    ));
                }
            }
            if let Some((key, options)) = initial {
                if let Err(error) = core
                    .home
                    .change_state(|state| state.options.insert(key, options))
                {
                    core.home
                        .log(&format!("Could not cache new session options: {error}"));
                }
            }
        }
        self.remember_options(core);
    }

    /// Keeps the options a live session last reported, so this thread shows them again after the
    /// agent is released or Verre restarts. Options that offer fewer than the thread showed
    /// before are held back until vouched for; if the session ends first, the thread shows and
    /// remembers the earlier ones again. Writers take `options_write` before reading the state,
    /// so the last writer always stores the newest report.
    fn remember_options(&self, core: &Core) {
        let _write = self.options_write.lock().unwrap();
        let (summary, options, generation, before, vouched) = {
            let state = self.state.lock().unwrap();
            if !state.options_live || !state.options_dirty {
                return;
            }
            let vouched = state
                .vouched_options
                .as_ref()
                .is_some_and(|(generation, options)| {
                    *options == state.options
                        && (*generation == state.generation || state.session.is_none())
                });
            let held = state
                .options_before
                .as_ref()
                .is_some_and(|before| offers_fewer(&state.options, before));
            if held && !vouched && state.session.is_some() {
                return;
            }
            (
                state.summary.clone(),
                state.options.clone(),
                state.generation,
                state.options_before.clone(),
                vouched,
            )
        };
        let mut remembered = options;
        if !vouched {
            let before = before.unwrap_or_else(|| core.cached_thread_options(&summary).0.options);
            if offers_fewer(&remembered, &before) {
                let mut state = self.state.lock().unwrap();
                if state.generation != generation || state.options != remembered {
                    return;
                }
                if state.session.is_some() {
                    state.options_before = Some(before);
                    return;
                }
                remembered = shown_again(before, &remembered);
                verre_agent_api::normalize_option_danger(&mut remembered);
                state.options.clone_from(&remembered);
                let options = remembered.clone();
                state.emit(core, ThreadEvent::Options { options });
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.options == remembered {
                state.options_dirty = false;
                state.options_before = None;
            }
        }
        if let Err(error) = core.store.set_thread_options(&summary.id, &remembered) {
            self.state.lock().unwrap().options_dirty = true;
            core.home.log(&format!(
                "Could not remember options of {}: {error}",
                summary.id
            ));
        }
    }

    fn save_option(core: &Core, thread_id: &str, id: &str, value: &str) -> Result<()> {
        core.home.change_state(|state| {
            let options = &mut state
                .threads
                .entry(thread_id.to_owned())
                .or_default()
                .options;
            remove_incompatible_option(thread_id, options, id);
            options.insert(id.to_owned(), value.to_owned());
        })
    }

    pub(crate) async fn respond(self: &Arc<Self>, params: ThreadRespondParams) -> Result<()> {
        let _operation = self.operations.lock().await;
        let (session, generation) = {
            let state = self.state.lock().unwrap();
            if !state.pending.contains_key(&params.request_id) {
                return Err(not_found("Request is no longer pending"));
            }
            (
                state
                    .session
                    .clone()
                    .ok_or_else(|| bad_request("Thread is not attached"))?,
                state.generation,
            )
        };
        session
            .respond(&params.request_id, params.resolution.clone())
            .await?;
        let core = self.core();
        {
            let mut state = self.state.lock().unwrap();
            if state.generation == generation {
                if let Some(event) = state.resolve(&params.request_id, params.resolution) {
                    state.emit(&core, event);
                    state.update_status();
                    state.changed(&core);
                }
            }
        }
        if self.ready_to_send() {
            let thread = self.clone();
            tokio::spawn(async move { thread.send_queued().await });
        }
        Ok(())
    }

    pub(crate) fn overlay_changed(&self) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        let thread = core.overlay(state.summary.clone());
        state.emit(
            &core,
            ThreadEvent::Summary {
                thread: thread.clone(),
            },
        );
        core.publish(ServerEvent::ThreadsUpserted {
            threads: vec![thread.clone()],
        });
        thread
    }

    pub(crate) fn acknowledge_failure(&self, failure_id: &str) -> ThreadSummary {
        let core = self.core();
        let mut state = self.state.lock().unwrap();
        if state.summary.status == ThreadStatus::Error
            && state.summary.unseen_failure_id.as_deref() == Some(failure_id)
        {
            state.summary.unseen_failure_id = None;
            state.changed_without_bump(&core);
        }
        core.overlay(state.summary.clone())
    }

    pub(crate) async fn detach(&self, force: bool) -> Result<()> {
        let _operation = self.operations.lock().await;
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        self.release(Release::Detach { force }).await?;
        let core = self.core();
        core.registry()
            .release_requested(&agent_id, || core.sessions.has_live(&agent_id))
            .await;
        Ok(())
    }

    pub(crate) async fn rollback(&self, params: &ThreadRollbackParams) -> Result<ThreadOpenResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let agent = registry.get(&summary.agent_id)?;
        if !agent.history_edit_capabilities().rollback_conversation {
            return Err(bad_request("Agent does not support conversation rollback"));
        }
        let _history_guard = core.history_edits.write().await;
        self.release(Release::Edit(params)).await?;
        let last_seen_native_id = {
            let state = self.state.lock().unwrap();
            state.check_rollback(params)?;
            state
                .native_user_ids
                .get(&params.last_seen_user_message_id)
                .map_or(params.last_seen_user_message_id.as_str(), String::as_str)
                .to_owned()
        };
        core.user_agent_call_on(&registry, &summary.agent_id, || {
            agent.rollback_conversation(
                &summary.native_id,
                summary.cwd.as_deref().map(Path::new),
                &params.before_turn_id,
                &last_seen_native_id,
            )
        })
        .await?;
        if let Err(error) = core.home.change_state(|state| {
            state
                .threads
                .entry(summary.id.clone())
                .or_default()
                .history_rolled_back = true;
        }) {
            core.home.log(&format!(
                "Could not record history rollback for {}: {error}",
                summary.id
            ));
        }
        self.reload_after_rollback(&summary).await?;
        Ok(self.snapshot(None))
    }

    async fn retry_history_reload(&self) -> Result<()> {
        let _operation = self.operations.lock().await;
        let summary = {
            let state = self.state.lock().unwrap();
            if !state.history_reload_needed {
                return Ok(());
            }
            state.summary.clone()
        };
        let core = self.core();
        let _history_guard = core.history_edits.write().await;
        self.reload_after_rollback(&summary).await
    }

    async fn reload_after_rollback(&self, summary: &ThreadSummary) -> Result<()> {
        let core = self.core();
        let registry = core.registry();
        let transcript = core
            .user_agent_call_on(&registry, &summary.agent_id, || async {
                let agent = registry.get(&summary.agent_id)?;
                core.read_authoritative_history_items(&agent, summary).await
            })
            .await;
        let mut state = self.state.lock().unwrap();
        if transcript.is_ok() || !state.history_reload_needed {
            state.clear_items();
            let error = match transcript {
                Ok(transcript) => {
                    for draft in transcript.items {
                        state.item(draft);
                    }
                    state.merge_history_usage(transcript.usage);
                    None
                }
                Err(error) => Some(error),
            };
            state.history_reload_needed = error.is_some();
            state.update_status();
            state.index_dirty = true;
            state.summary.updated_at = state.summary.updated_at.max(now());
            state.events.clear();
            state.seq += 1;
            core.thread_changed(state.summary.clone());
            core.publish(ServerEvent::AppResync {});
            return error.map_or(Ok(()), Err).map_err(rollback_reload_error);
        }
        transcript.map(|_| ()).map_err(rollback_reload_error)
    }

    /// Runs beside the conversation, so it holds no operation lock while the agent answers.
    pub(crate) async fn side_question(self: &Arc<Self>, question: &str) -> Result<String> {
        let core = self.core();
        let agent_id = self.state.lock().unwrap().summary.agent_id.clone();
        if !core.agent_info(&agent_id).await?.capabilities.side_question {
            return Err(bad_request("Agent does not support side questions"));
        }
        let session = {
            let _operation = self.operations.lock().await;
            let session = self.attach(None).await?;
            self.state.lock().unwrap().side_questions += 1;
            session
        };
        let _pending = SideQuestion(self);
        let registry = core.registry();
        core.user_agent_call_on(&registry, &agent_id, || session.side_question(question))
            .await
    }

    pub(crate) async fn rewind_files(
        self: &Arc<Self>,
        user_message_id: &str,
        dry_run: bool,
    ) -> Result<RewindFilesResult> {
        let _operation = self.operations.lock().await;
        let summary = self.state.lock().unwrap().editable_history()?;
        let core = self.core();
        core.check_agent_enabled(&summary.agent_id)?;
        let registry = core.registry();
        let capabilities = registry.get(&summary.agent_id)?.history_edit_capabilities();
        if dry_run && !capabilities.preview_rewind_files {
            return Err(bad_request("Agent does not support file rewind previews"));
        }
        if !dry_run && !capabilities.rewind_files {
            return Err(bad_request("Agent does not support file rewind"));
        }
        let session = self.attach(None).await?;
        let _guard = registry.enter(&summary.agent_id, true).await?;
        session.rewind_files(user_message_id, dry_run).await
    }

    pub(crate) fn background_processes(&self) -> usize {
        let session = self.state.lock().unwrap().session.clone();
        session.map_or(0, |session| session.background_processes())
    }

    async fn release(&self, reason: Release<'_>) -> Result<()> {
        let core = self.core();
        let idle = match reason {
            Release::Idle(duration) => Some(duration),
            Release::Restart => Some(Duration::ZERO),
            _ => None,
        };
        let agent_id = {
            let state = self.state.lock().unwrap();
            if state.session.is_none() {
                return Ok(());
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            state.summary.agent_id.clone()
        };
        let registry = core.registry();
        let _guard = if registry.get(&agent_id).is_ok() {
            registry.enter(&agent_id, false).await.ok()
        } else {
            None
        };
        let background = self.background_processes();
        let (session, id) = {
            let mut state = self.state.lock().unwrap();
            if let Release::Edit(params) = reason {
                state.check_rollback(params)?;
            }
            if background > 0 {
                match reason {
                    Release::Idle(_) => return Ok(()),
                    Release::Shutdown | Release::Detach { force: true } => {}
                    Release::Edit(params) if params.allow_background_release == Some(true) => {}
                    _ => {
                        return Err(AgentError::new(
                            ErrorCode::BackgroundWork,
                            format!("{background} background process(es) in this agent runtime are still running"),
                        ));
                    }
                }
            }
            if !matches!(reason, Release::Shutdown) && !state.pending.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::Busy,
                    "Thread has unanswered requests",
                ));
            }
            if idle.is_some_and(|idle| !state.can_release_idle(idle)) {
                return Ok(());
            }
            let Some(session) = state.session.take() else {
                return Ok(());
            };
            state.generation += 1;
            if !state.queue.is_empty() {
                state.queue.clear();
                state.emit(
                    &core,
                    ThreadEvent::Queue {
                        messages: Vec::new(),
                    },
                );
            }
            state.cancel_pending(&core, |_| true);
            state.summary.live = false;
            state.status = ThreadStatus::Idle;
            state.update_status();
            state.changed_without_bump(&core);
            (session, state.summary.id.clone())
        };
        self.remember_options(&core);
        let reason = match reason {
            Release::Shutdown => "shutdown",
            Release::Edit(_) => "history edit",
            Release::Restart => "option change",
            Release::Idle(_) => "idle",
            Release::Detach { .. } => "user detach",
        };
        core.home.log(&format!(
            "Released {id} ({reason}); {background} background process(es) were running"
        ));
        session.detach().await;
        self.persist_log(&core, &id, &session);
        registry.request_release(&agent_id);
        Ok(())
    }

    async fn maintain(&self, idle: Option<Duration>) {
        let Ok(_operation) = self.operations.try_lock() else {
            return;
        };
        if let Some(idle) = idle {
            let _ = self.release(Release::Idle(idle)).await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(session) = &state.session {
            if state
                .raw_saved_at
                .is_none_or(|saved| saved < state.last_activity)
            {
                self.persist_log(&self.core(), &state.summary.id, session);
                state.raw_saved_at = Some(Instant::now());
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        let _operation = self.operations.lock().await;
        let _ = self.release(Release::Shutdown).await;
    }

    pub(crate) fn raw(&self, params: ThreadRawParams) -> Result<ThreadRawResult> {
        let state = self.state.lock().unwrap();
        let core = self.core();
        let mut entries = if let Some(session) = &state.session {
            let entries = session.wire_log().snapshot();
            core.home.write_raw(&params.thread_id, &entries)?;
            entries
        } else {
            core.home.read_raw(&params.thread_id)?
        };
        let prefix = raw_prefix_len(&entries);
        let limit = page_limit(params.limit, 500, 5000).max(prefix);
        entries.drain(prefix..prefix.max(entries.len().saturating_sub(limit - prefix)));
        Ok(ThreadRawResult { entries })
    }

    fn persist_log(&self, core: &Core, id: &str, session: &Arc<dyn Session>) {
        if let Err(error) = core.home.write_raw(id, &session.wire_log().snapshot()) {
            core.home.log(&format!("Wire log write failed: {error}"));
        }
    }
}

fn raw_prefix_len(entries: &[RawEntry]) -> usize {
    if !entries
        .first()
        .is_some_and(|entry| entry.direction == RawDirection::Spawn)
    {
        return 0;
    }
    let mut prefix = 1;
    let mut initialize = None;
    for entry in entries.iter().skip(1).take(3) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&entry.text) else {
            break;
        };
        match value["method"].as_str() {
            Some("initialize") => initialize = value.get("id").cloned(),
            Some("initialized") => {}
            None if initialize.as_ref().is_some_and(|id| id == &value["id"]) => {}
            _ => break,
        }
        prefix += 1;
    }
    prefix
}

impl Timeline {
    fn confirm_turn_end(&mut self, id: String) -> bool {
        self.by_id.get(&id).is_some_and(|&index| {
            matches!(
                self.items[index].kind,
                ItemKind::TurnEnd {
                    stop_reason: StopReason::EndTurn | StopReason::MaxTokens | StopReason::Refusal,
                    ..
                }
            )
        }) && self.confirmed_turn_ends.insert(id)
    }

    fn settle_tool(
        &mut self,
        call_id: &str,
        status: ToolStatus,
        exit_code: Option<i32>,
    ) -> Option<ThreadEvent> {
        let item = self.items.iter().rfind(|item| {
            matches!(&item.kind, ItemKind::ToolCall(tool)
            if tool.call_id == call_id && tool.status == ToolStatus::InProgress)
        })?;
        let ItemKind::ToolCall(mut tool) = item.kind.clone() else {
            return None;
        };
        tool.status = status;
        if let Some(code) = exit_code {
            for block in &mut tool.content {
                if let ToolContent::Terminal { exit_code, .. } = block {
                    *exit_code = Some(code);
                }
            }
        }
        let draft = ItemDraft {
            id: item.id.clone(),
            ts: item.ts,
            turn_id: item.turn_id.clone(),
            kind: ItemKind::ToolCall(tool),
        };
        self.index_dirty = true;
        Some(self.item(draft))
    }

    fn new(summary: ThreadSummary) -> Self {
        Self {
            status: summary.status,
            summary,
            session: None,
            generation: 0,
            last_activity: Instant::now(),
            last_access: Instant::now(),
            raw_saved_at: None,
            pending: HashMap::new(),
            queue: VecDeque::new(),
            queue_seq: 0,
            accepted_sends: VecDeque::new(),
            options: Vec::new(),
            commands: Vec::new(),
            usage: ThreadUsage::default(),
            items: Vec::new(),
            by_id: HashMap::new(),
            seq: 0,
            events: VecDeque::new(),
            children: HashMap::new(),
            native_children: HashMap::new(),
            native_user_ids: HashMap::new(),
            confirmed_turn_ends: HashSet::new(),
            index_dirty: false,
            history_part: None,
            options_live: false,
            options_dirty: false,
            options_before: None,
            vouched_options: None,
            unapplied_choices: Vec::new(),
            initial_options: None,
            history_reload_needed: false,
            side_questions: 0,
            session_items: false,
        }
    }

    fn record_send(&mut self, attempt: Option<(String, String)>) {
        if let Some(key) = attempt {
            if self.accepted_sends.len() == RETAINED_SENDS {
                self.accepted_sends.pop_front();
            }
            self.accepted_sends.push_back(key);
        }
    }

    fn page(&self, end: usize, limit: Option<u32>) -> ThreadItemsResult {
        let start = end.saturating_sub(page_limit(limit, 200, 2000));
        ThreadItemsResult {
            items: self.items[start..end].to_vec(),
            has_more: start > 0,
        }
    }

    fn active(&self) -> bool {
        matches!(
            self.status,
            ThreadStatus::Running | ThreadStatus::AwaitingInput
        ) || !self.pending.is_empty()
    }

    fn editable_history(&self) -> Result<ThreadSummary> {
        if self.active() || !self.queue.is_empty() || self.side_questions > 0 {
            return Err(AgentError::new(
                ErrorCode::Busy,
                "Wait for the current turn, queued messages and side questions to finish before editing history",
            ));
        }
        if !self.summary.resumable {
            return Err(AgentError::new(
                ErrorCode::NotResumable,
                "Thread is read-only",
            ));
        }
        Ok(self.summary.clone())
    }

    fn check_rollback(&self, params: &ThreadRollbackParams) -> Result<()> {
        self.editable_history()?;
        let mut messages = self
            .items
            .iter()
            .rev()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }));
        if !messages
            .clone()
            .next()
            .is_some_and(|item| item.id == params.last_seen_user_message_id)
            || (self.session.is_some()
                && !messages.any(|item| item.turn_id.as_ref() == Some(&params.before_turn_id)))
        {
            return Err(bad_request(
                "The conversation changed. Reopen the message and try again",
            ));
        }
        Ok(())
    }

    fn can_release_idle(&self, idle: Duration) -> bool {
        !self.active()
            && self.queue.is_empty()
            && self.side_questions == 0
            && self.last_activity.elapsed() >= idle
    }

    fn set_children(&mut self, children: Vec<(String, ThreadParent)>) {
        self.children.clear();
        for (child, link) in children {
            if let Some(call_id) = link.call_id {
                self.children.entry(call_id).or_default().push(child);
            }
        }
    }

    fn decorate(&self, kind: &mut ItemKind) {
        if let ItemKind::ToolCall(call) = kind {
            call.child_thread_ids = self
                .children
                .get(&call.call_id)
                .cloned()
                .unwrap_or_default();
        }
    }

    fn clear_items(&mut self) {
        self.items.clear();
        self.by_id.clear();
        self.pending.clear();
        self.native_children.clear();
        self.native_user_ids.clear();
        self.confirmed_turn_ends.clear();
        self.usage = ThreadUsage::default();
        self.status = ThreadStatus::Idle;
        self.session_items = false;
        self.history_part = None;
    }

    /// A store with its own item IDs has not yet recorded every prompt of the session that just
    /// ended, or the end of its last turn, so replacing the session's items with it would hide
    /// the latest turns.
    fn store_behind(&self, transcript: &Transcript) -> bool {
        /// Prompts, and whether the last one's turn has ended.
        fn progress<'a>(
            kinds: impl DoubleEndedIterator<Item = &'a ItemKind> + Clone,
        ) -> (usize, bool) {
            let prompts = kinds
                .clone()
                .filter(|kind| matches!(kind, ItemKind::UserMessage { .. }))
                .count();
            let ended = kinds
                .rev()
                .take_while(|kind| !matches!(kind, ItemKind::UserMessage { .. }))
                .any(|kind| matches!(kind, ItemKind::TurnEnd { .. }));
            (prompts, ended)
        }
        if !transcript.store_ids || !self.session_items {
            return false;
        }
        let (stored, stored_ended) = progress(transcript.items.iter().map(|draft| &draft.kind));
        let (seen, seen_ended) = progress(self.items.iter().map(|item| &item.kind));
        stored < seen || (stored == seen && seen_ended && !stored_ended)
    }

    /// Replaces the timeline with stored history whose IDs cannot be matched to the session's.
    /// The sequence number it skips makes clients reopen the thread rather than patch it.
    fn rebuild(&mut self, transcript: Transcript) {
        self.clear_items();
        for draft in transcript.items {
            self.item(draft);
        }
        self.merge_history_usage(transcript.usage);
        self.update_status();
        self.events.clear();
        self.seq += 1;
    }

    fn merge_history_usage(&mut self, usage: ThreadUsage) {
        if usage.last_turn.is_some() {
            self.usage.last_turn = usage.last_turn;
        }
        if usage.total.is_some() {
            self.usage.total = usage.total;
        }
    }

    fn merge_history(&mut self, mut drafts: Vec<ItemDraft>) -> Vec<ThreadEvent> {
        if drafts.iter().any(|draft| {
            draft
                .turn_id
                .as_deref()
                .is_some_and(|id| id.starts_with("replay:"))
        }) {
            self.align_acp_replay(&mut drafts);
        }
        let history_ids: HashSet<String> = drafts.iter().map(|draft| draft.id.clone()).collect();
        let history_turn_ids: HashSet<String> = drafts
            .iter()
            .filter_map(|draft| draft.turn_id.clone())
            .collect();
        let mut claimed: HashSet<String> = HashSet::new();
        let mut events = Vec::new();
        for mut draft in drafts {
            if !self.by_id.contains_key(&draft.id) {
                if let ItemKind::UserMessage { content } = &draft.kind {
                    let existing = self.items.iter().find(|item| {
                        !history_ids.contains(&item.id)
                            && !claimed.contains(&item.id)
                            && matches!(&item.kind, ItemKind::UserMessage { content: c } if c == content)
                            && (item.turn_id.is_none()
                                || draft.turn_id.is_none()
                                || item.turn_id == draft.turn_id
                                || item
                                    .turn_id
                                    .as_deref()
                                    .is_some_and(|tid| !history_turn_ids.contains(tid)))
                    });
                    if let Some(existing) = existing {
                        claimed.insert(existing.id.clone());
                        draft.id = existing.id.clone();
                        draft.ts = draft.ts.or(existing.ts);
                    }
                }
            }
            if let Some(existing) = self.by_id.get(&draft.id).map(|&index| &self.items[index]) {
                draft.ts = draft.ts.or(existing.ts);
                if self.summary.agent_id == "deepseek" {
                    if let (ItemKind::ToolCall(stored), ItemKind::ToolCall(live)) =
                        (&mut draft.kind, &existing.kind)
                    {
                        let mut merged = live.clone();
                        if !matches!(
                            live.status,
                            verre_proto::ToolStatus::Completed | verre_proto::ToolStatus::Failed
                        ) {
                            merged.status = stored.status;
                        }
                        if merged.input.is_none() {
                            merged.input = stored.input.take();
                        }
                        if merged.output.is_none() {
                            merged.output = stored.output.take();
                        }
                        if merged.content.is_empty() {
                            std::mem::swap(&mut merged.content, &mut stored.content);
                        }
                        *stored = merged;
                    }
                }
                if let (
                    ItemKind::TurnEnd {
                        usage, duration_ms, ..
                    },
                    ItemKind::TurnEnd {
                        usage: old_usage,
                        duration_ms: old_duration,
                        ..
                    },
                ) = (&mut draft.kind, &existing.kind)
                {
                    *usage = usage.take().or_else(|| old_usage.clone());
                    *duration_ms = duration_ms.or(*old_duration);
                }
            }
            self.decorate(&mut draft.kind);
            let unchanged = self.by_id.get(&draft.id).is_some_and(|index| {
                let item = &self.items[*index];
                item.kind == draft.kind && item.ts == draft.ts && item.turn_id == draft.turn_id
            });
            if !unchanged {
                events.push(self.apply_item(draft, true));
            }
        }
        events
    }

    fn matches_deepseek_image_message(&self, stored: &ItemKind, live: &ItemKind) -> bool {
        if self.summary.agent_id != "deepseek" {
            return false;
        }
        let (ItemKind::UserMessage { content: stored }, ItemKind::UserMessage { content: live }) =
            (stored, live)
        else {
            return false;
        };
        stored.len() == live.len()
            && stored.iter().zip(live).all(|(stored, live)| {
                stored == live
                    || matches!((stored, live), (
                ContentBlock::Image { mime_type: stored, data: None, uri: None },
                ContentBlock::Image { mime_type: live, .. }
            ) if stored == live)
            })
    }

    fn align_acp_replay(&self, drafts: &mut Vec<ItemDraft>) {
        let visible = |kind: &ItemKind| {
            matches!(
                kind,
                ItemKind::UserMessage { .. } | ItemKind::AgentMessage { .. }
            )
        };
        let mut messages = HashMap::new();
        let mut turns = HashMap::new();
        let native_ids: HashSet<_> = drafts.iter().map(|draft| draft.id.as_str()).collect();
        for (stored, live) in drafts
            .iter()
            .filter(|draft| visible(&draft.kind))
            .zip(self.items.iter().filter(|item| visible(&item.kind)))
        {
            if stored.id != live.id
                && ((stored.kind != live.kind
                    && !self.matches_deepseek_image_message(&stored.kind, &live.kind))
                    || native_ids.contains(live.id.as_str())
                    || self.by_id.contains_key(&stored.id))
            {
                break;
            }
            messages.insert(stored.id.clone(), live);
            if let (Some(stored_turn), Some(live_turn)) = (&stored.turn_id, &live.turn_id) {
                turns.insert(stored_turn.clone(), live_turn);
            }
        }
        let endings: HashMap<_, _> = self
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::TurnEnd { .. }))
            .filter_map(|item| Some((item.turn_id.as_ref()?, item)))
            .collect();
        let mut represented_endings = HashSet::new();
        drafts.retain_mut(|draft| {
            if let Some(live) = messages.get(&draft.id) {
                draft.id.clone_from(&live.id);
                draft.ts = draft.ts.or(live.ts);
                if self.matches_deepseek_image_message(&draft.kind, &live.kind) {
                    draft.kind = live.kind.clone();
                }
            }
            if let Some(turn) = draft.turn_id.as_ref().and_then(|id| turns.get(id)) {
                draft.turn_id = Some((*turn).clone());
                if matches!(draft.kind, ItemKind::TurnEnd { .. }) {
                    if !represented_endings.insert(*turn) {
                        return false;
                    }
                    if let Some(live) = endings.get(turn) {
                        draft.id.clone_from(&live.id);
                        if let (
                            ItemKind::TurnEnd {
                                usage,
                                duration_ms,
                                stop_reason,
                            },
                            ItemKind::TurnEnd {
                                usage: old_usage,
                                duration_ms: old_duration,
                                stop_reason: old_reason,
                            },
                        ) = (&mut draft.kind, &live.kind)
                        {
                            *usage = usage.take().or_else(|| old_usage.clone());
                            *duration_ms = duration_ms.or(*old_duration);
                            *stop_reason = *old_reason;
                        }
                        draft.ts = draft.ts.or(live.ts);
                    }
                }
            }
            true
        });
    }

    fn item(&mut self, draft: ItemDraft) -> ThreadEvent {
        self.apply_item(draft, false)
    }

    fn apply_item(&mut self, mut draft: ItemDraft, from_history: bool) -> ThreadEvent {
        if let ItemKind::ToolCall(call) = &draft.kind {
            if !call.child_thread_ids.is_empty() {
                self.native_children
                    .insert(call.call_id.clone(), call.child_thread_ids.clone());
            }
        }
        self.decorate(&mut draft.kind);
        let next = self.items.len();
        let index = *self.by_id.entry(draft.id.clone()).or_insert(next);
        let item = Item {
            id: draft.id,
            ordinal: index as u64 + 1,
            ts: draft.ts,
            turn_id: draft.turn_id,
            kind: draft.kind,
        };
        let update_turn_status = !from_history
            || index + 1 >= self.items.len()
            || !self.items[index + 1..]
                .iter()
                .any(|later| matches!(later.kind, ItemKind::TurnEnd { .. }));
        if let ItemKind::TurnEnd {
            stop_reason, usage, ..
        } = &item.kind
        {
            if update_turn_status {
                self.status = if *stop_reason == StopReason::Error {
                    ThreadStatus::Error
                } else {
                    ThreadStatus::Idle
                };
                if let Some(usage) = usage {
                    self.usage.last_turn = Some(usage.clone());
                }
            }
        }
        if let ItemKind::Request(request) = &item.kind {
            if request.resolution.is_none() {
                self.pending.insert(request.request_id.clone(), index);
            } else {
                self.pending.remove(&request.request_id);
            }
        }
        if index == next {
            self.items.push(item.clone());
            ThreadEvent::ItemAdded { item }
        } else {
            self.items[index] = item.clone();
            ThreadEvent::ItemUpdated { item }
        }
    }

    fn delta(&mut self, item_id: String, delta: String) -> Option<ThreadEvent> {
        let index = *self.by_id.get(&item_id)?;
        match &mut self.items[index].kind {
            ItemKind::AgentMessage { text, .. } | ItemKind::Reasoning { text, .. } => {
                text.push_str(&delta)
            }
            _ => return None,
        }
        Some(ThreadEvent::TextDelta { item_id, delta })
    }

    fn notice(&mut self, text: String) -> ThreadEvent {
        self.notice_with_level(NoticeLevel::Error, text)
    }

    fn info_notice(&mut self, text: String) -> ThreadEvent {
        self.notice_with_level(NoticeLevel::Info, text)
    }

    fn notice_with_level(&mut self, level: NoticeLevel, text: String) -> ThreadEvent {
        self.item(ItemDraft {
            id: format!("verre:notice:{}", self.items.len()),
            ts: Some(now()),
            turn_id: None,
            kind: ItemKind::Notice {
                level,
                text,
                detail: None,
            },
        })
    }

    /// Options the agent's session reported; `remember_options` decides whether they are
    /// remembered for the thread.
    fn set_options(&mut self, options: &[ConfigOption]) {
        self.show_options(options);
        self.options_live = true;
        self.options_dirty = true;
    }

    /// The agent confirmed a turn while this showed its options, so its session works: they are
    /// vouched for, and later reports are compared with them. Returns the options it started
    /// with, to cache for its agent unless it has offered more since.
    fn vouch_confirmed(&mut self, generation: u64) -> Option<StartingOptions> {
        let options = self.options.clone();
        let initial = self
            .initial_options
            .take()
            .filter(|(_, initial)| !offers_fewer(&initial.options, &options));
        self.options_before = Some(options.clone());
        self.vouched_options = Some((generation, options));
        initial
    }

    /// Options shown until the session reports its own.
    fn show_options(&mut self, options: &[ConfigOption]) {
        self.options = options.to_vec();
        if let Some(model) = options
            .iter()
            .find(|option| option.category == ConfigCategory::Model)
        {
            self.summary.model = Some(model.current_value.clone());
        }
    }

    fn resolve(&mut self, id: &str, resolution: RequestResolution) -> Option<ThreadEvent> {
        let item = &mut self.items[self.pending.remove(id)?];
        if let ItemKind::Request(request) = &mut item.kind {
            request.resolution = Some(resolution);
        }
        if self.pending.is_empty() && self.status == ThreadStatus::AwaitingInput {
            self.status = ThreadStatus::Running;
        }
        Some(ThreadEvent::ItemUpdated { item: item.clone() })
    }

    fn cancel_pending(&mut self, core: &Core, matches: impl Fn(&Item) -> bool) {
        let requests: Vec<_> = self
            .pending
            .iter()
            .filter(|&(_, index)| matches(&self.items[*index]))
            .map(|(id, _)| id.clone())
            .collect();
        for request in requests {
            if let Some(event) = self.resolve(&request, RequestResolution::Cancelled) {
                self.emit(core, event);
            }
        }
    }

    /// The user turns of the whole thread with short previews.
    pub(crate) fn turns(&self) -> ThreadTurnsResult {
        const PREVIEW: usize = 160;
        let preview = |text: &str| -> String {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match text.char_indices().nth(PREVIEW) {
                Some((at, _)) => format!("{}…", &text[..at]),
                None => text,
            }
        };
        let mut turns: Vec<ThreadTurn> = Vec::new();
        for item in &self.items {
            match &item.kind {
                ItemKind::UserMessage { content } => {
                    let text = content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    turns.push(ThreadTurn {
                        item_id: item.id.clone(),
                        ordinal: item.ordinal,
                        prompt: preview(&text),
                        reply: None,
                    });
                }
                ItemKind::AgentMessage { text, .. } if !text.trim().is_empty() => {
                    if let Some(turn) = turns.last_mut() {
                        turn.reply = Some(preview(text));
                    }
                }
                _ => {}
            }
        }
        ThreadTurnsResult { turns }
    }

    fn update_status(&mut self) {
        if self.status != ThreadStatus::Error {
            self.summary.unseen_failure_id = None;
        }
        self.summary.status = if self.pending.is_empty() {
            self.status
        } else {
            ThreadStatus::AwaitingInput
        };
    }

    fn update_live_status(&mut self, previous: ThreadStatus) {
        if self.status == ThreadStatus::Error && previous != ThreadStatus::Error {
            self.summary.unseen_failure_id = Some(crate::home::secret(16).unwrap_or_else(|_| {
                let next = NEXT_FAILURE.fetch_add(1, Ordering::Relaxed);
                format!("{}:{next}", now())
            }));
        }
        self.update_status();
    }

    fn emit(&mut self, core: &Core, event: ThreadEvent) {
        self.seq += 1;
        let event = Arc::new(ServerEvent::Thread {
            thread_id: self.summary.id.clone(),
            seq: self.seq,
            event,
        });
        if self.events.len() == RETAINED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event.clone());
        core.broadcast(event);
    }

    fn changed(&mut self, core: &Core) {
        self.summary.updated_at = self.summary.updated_at.max(now());
        self.changed_without_bump(core);
    }

    fn changed_without_bump(&mut self, core: &Core) {
        self.emit(
            core,
            ThreadEvent::Summary {
                thread: core.overlay(self.summary.clone()),
            },
        );
        core.thread_changed(self.summary.clone());
    }
}

/// Whether `options` are `before` with some options missing and none of their own, as an agent
/// that lost its backend reports them. A catalog that changed brings options of its own, so it
/// is remembered as reported.
pub(crate) fn offers_fewer(options: &[ConfigOption], before: &[ConfigOption]) -> bool {
    let has = |options: &[ConfigOption], id: &str| options.iter().any(|option| option.id == id);
    before.iter().any(|old| !has(options, &old.id))
        && options.iter().all(|option| has(before, &option.id))
}

/// Whether `options` show `value` as the model; an agent that lost its backend offers no models.
fn shows_model(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options.iter().any(|option| {
        option.id == id && option.category == ConfigCategory::Model && option.current_value == value
    })
}

fn offers_choice(options: &[ConfigOption], id: &str, value: &str) -> bool {
    options
        .iter()
        .any(|option| option.id == id && option.choices.iter().any(|choice| choice.value == value))
}

/// The options a thread shows again when its session ended while showing `shown`, fewer than
/// `before`: `before`, with the options the session showed in place of the earlier ones, so a
/// choice made or refused during the session stays as the agent reported it.
fn shown_again(before: Vec<ConfigOption>, shown: &[ConfigOption]) -> Vec<ConfigOption> {
    before
        .into_iter()
        .map(|earlier| {
            shown
                .iter()
                .find(|option| option.id == earlier.id)
                .cloned()
                .unwrap_or(earlier)
        })
        .collect()
}

fn split_id(id: &str) -> Result<(&str, &str)> {
    id.split_once(':')
        .filter(|(agent, native)| !agent.is_empty() && !native.is_empty())
        .ok_or_else(|| bad_request("Expected a thread id of the form agent:native-id"))
}

fn remove_incompatible_option(thread_id: &str, options: &mut BTreeMap<String, String>, id: &str) {
    if !thread_id.starts_with("codex:") {
        return;
    }
    match id {
        "permissions" => options.remove("sandbox"),
        "sandbox" => options.remove("permissions"),
        _ => None,
    };
}

fn rollback_reload_error(error: AgentError) -> AgentError {
    AgentError::new(
        ErrorCode::DeliveryUnknown,
        format!(
            "Conversation was rolled back, but history reload failed: {}",
            error.message
        ),
    )
}

fn new_summary(
    agent_id: &str,
    native_id: &str,
    title: String,
    cwd: Option<String>,
) -> ThreadSummary {
    let timestamp = now();
    let mut summary = ThreadSummary {
        id: format!("{agent_id}:{native_id}"),
        agent_id: agent_id.into(),
        native_id: native_id.into(),
        title,
        preview: None,
        cwd,
        created_at: Some(timestamp),
        updated_at: timestamp,
        source: ThreadSource::Verre,
        origin: None,
        status: ThreadStatus::Idle,
        unseen_failure_id: None,
        live: false,
        resumable: true,
        parent: None,
        child_count: 0,
        model: None,
        archived: false,
        pinned: false,
        internal: false,
    };
    summary.internal = crate::storage::classified(&summary);
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
        ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: turn_id.map(Into::into),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text { text: text.into() }],
            },
        }
    }

    fn user_count(state: &Timeline) -> usize {
        state
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .count()
    }

    #[test]
    fn deepseek_history_merge_keeps_live_tool_details_and_image_data() {
        let mut state = Timeline::new(new_summary("deepseek", "dsh", "DSH".into(), None));
        let image = |data| ContentBlock::Image {
            mime_type: "image/png".into(),
            data,
            uri: None,
        };
        let request = |id: &str, turn: &str, data| ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: Some(turn.into()),
            kind: ItemKind::UserMessage {
                content: vec![image(data)],
            },
        };
        state.item(request("local-image", "live", Some("live-image".into())));
        let call = verre_proto::ToolCall {
            call_id: "example".into(),
            kind: verre_proto::ToolKind::Edit,
            name: Some("edit".into()),
            title: "Edit the test file".into(),
            status: verre_proto::ToolStatus::Completed,
            input: None,
            output: None,
            content: vec![verre_proto::ToolContent::Text {
                text: "Live detail".into(),
            }],
            locations: vec![verre_proto::ToolLocation {
                path: "test.txt".into(),
                line: Some(1),
            }],
            child_thread_ids: Vec::new(),
        };
        let mut tool = ItemDraft {
            id: "tool:example".into(),
            ts: None,
            turn_id: Some("live".into()),
            kind: ItemKind::ToolCall(call.clone()),
        };
        state.item(tool.clone());
        let ItemKind::ToolCall(stored) = &mut tool.kind else {
            unreachable!()
        };
        stored.kind = verre_proto::ToolKind::Other;
        stored.title = "edit".into();
        stored.status = verre_proto::ToolStatus::Failed;
        stored.locations.clear();
        stored.content.clear();
        tool.turn_id = Some("replay:dsh:1:1".into());
        state.merge_history(vec![
            request("message:user:1", "replay:dsh:1:1", None),
            tool,
        ]);
        assert_eq!(state.items.len(), 2);
        assert_eq!(
            state.items[0].kind,
            request("local-image", "live", Some("live-image".into())).kind
        );
        assert_eq!(state.items[1].kind, ItemKind::ToolCall(call));
    }

    #[test]
    fn store_history_with_its_own_ids_replaces_session_items_once_complete() {
        let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        let session = |turn: usize, prompt: &str| {
            let turn_id = format!("acp:1:turn:{turn}");
            [
                user(&format!("acp:1:user:{turn}"), Some(&turn_id), prompt),
                assistant(&format!("acp:1:message:{turn}"), Some(&turn_id), "answer"),
                ItemDraft::turn_end(&turn_id, StopReason::EndTurn, None, Some(5), None),
            ]
        };
        let store = |turns: &[&str]| Transcript {
            items: turns
                .iter()
                .enumerate()
                .flat_map(|(index, prompt)| {
                    let turn_id = format!("turn-{index}");
                    [
                        user(&format!("step-{index}"), Some(&turn_id), prompt),
                        assistant(&format!("step-{index}-text"), Some(&turn_id), "answer"),
                        ItemDraft::turn_end(&turn_id, StopReason::EndTurn, None, None, None),
                    ]
                })
                .collect(),
            store_ids: true,
            ..Transcript::default()
        };
        for item in session(1, "first").into_iter().chain(session(2, "second")) {
            state.item(item);
        }
        state.session_items = true;
        let seq = state.seq;

        assert!(state.store_behind(&store(&["first"])));
        assert!(!state.store_behind(&Transcript {
            store_ids: false,
            ..store(&["first"])
        }));
        let mut unanswered = store(&["first", "second"]);
        unanswered.items.truncate(4);
        assert!(
            state.store_behind(&unanswered),
            "the last answer is not stored yet"
        );
        let complete = store(&["first", "second"]);
        assert!(!state.store_behind(&complete));
        state.rebuild(complete.clone());
        assert_eq!(
            state.seq,
            seq + 1,
            "the skipped number makes clients reopen"
        );
        assert!(!state.session_items);
        let ids: Vec<_> = state.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "step-0",
                "step-0-text",
                "turn-0:end",
                "step-1",
                "step-1-text",
                "turn-1:end"
            ]
        );
        assert_eq!(user_count(&state), 2);
        assert_eq!(state.items[3].turn_id.as_deref(), Some("turn-1"));
        assert!(!state.store_behind(&store(&["first"])));
        assert!(state.merge_history(complete.items).is_empty());
    }
    #[test]
    fn turns_list_each_prompt_with_its_last_answer() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("u1", Some("turn-1"), "  first\n question  "));
        state.item(assistant("a1", Some("turn-1"), "thinking out loud"));
        state.item(assistant("a2", Some("turn-1"), "final answer"));
        state.item(user("u2", Some("turn-2"), &"long ".repeat(60)));
        let turns = state.turns().turns;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].item_id, "u1");
        assert_eq!(turns[0].prompt, "first question");
        assert_eq!(turns[0].reply.as_deref(), Some("final answer"));
        assert!(turns[0].ordinal < turns[1].ordinal);
        assert_eq!(turns[1].reply, None);
        assert_eq!(turns[1].prompt.chars().count(), 161);
        assert!(turns[1].prompt.ends_with('…'));
    }

    #[test]
    fn history_user_message_reuses_live_local_id() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "question"));
        state.item(user("local-user:2", None, "second"));
        let events = state.merge_history(vec![
            user("native-1", Some("turn-1"), "question"),
            user("native-2", Some("turn-2"), "second"),
        ]);
        assert_eq!(user_count(&state), 2);
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|event| matches!(event, ThreadEvent::ItemUpdated { .. })));
        assert_eq!(state.items[0].id, "local-user:1");
        assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn identical_history_user_messages_are_each_matched_once() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "again"));
        state.merge_history(vec![
            user("native-1", Some("turn-1"), "again"),
            user("native-2", Some("turn-2"), "again"),
        ]);
        assert_eq!(user_count(&state), 2);
    }

    #[test]
    fn acp_replay_aligns_repeated_turns_by_order_and_keeps_live_completion() {
        let mut state = Timeline::new(new_summary("kiro", "session", "Test".into(), None));
        let items = |prefix: &str, duration_ms| {
            (0..2)
                .flat_map(|index| {
                    let turn = format!("{prefix}:{index}");
                    [
                        user(&format!("{turn}:user"), Some(&turn), "Repeat"),
                        ItemDraft {
                            id: format!("{turn}:answer"),
                            turn_id: Some(turn.clone()),
                            ts: None,
                            kind: ItemKind::AgentMessage {
                                text: "Done".into(),
                                streaming: false,
                            },
                        },
                        ItemDraft::turn_end(&turn, StopReason::EndTurn, None, duration_ms, None),
                    ]
                })
                .collect::<Vec<_>>()
        };
        for item in items("acp:live", Some(42)) {
            state.item(item);
        }
        let mut replay = items("replay:stored", None);
        replay.push(user("external", Some("replay:external"), "New"));
        assert_eq!(state.merge_history(replay.clone()).len(), 1);
        assert!(state.merge_history(replay).is_empty());
        assert_eq!(state.items.len(), 7);
        assert!(matches!(
            state.items[2].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(42),
                ..
            }
        ));
        assert!(matches!(
            state.items[5].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(42),
                ..
            }
        ));
    }

    fn assistant(id: &str, turn_id: Option<&str>, text: &str) -> ItemDraft {
        ItemDraft {
            id: id.into(),
            ts: None,
            turn_id: turn_id.map(Into::into),
            kind: ItemKind::AgentMessage {
                text: text.into(),
                streaming: false,
            },
        }
    }

    #[test]
    fn consecutive_identical_user_messages_stay_deduped_across_rescans() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-user:1", None, "ping"));
        state.item(user("local-user:2", None, "ping"));

        let first_rescan = vec![
            user("native-1", Some("turn-1"), "ping"),
            user("native-2", Some("turn-2"), "ping"),
        ];
        assert_eq!(state.merge_history(first_rescan.clone()).len(), 2);
        assert_eq!(user_count(&state), 2);
        assert!(state.merge_history(first_rescan).is_empty());

        let full_rescan = vec![
            user("native-1", Some("turn-1"), "ping"),
            user("native-2", Some("turn-2"), "ping"),
            user("native-3", Some("turn-3"), "ping"),
        ];
        assert_eq!(state.merge_history(full_rescan.clone()).len(), 1);
        assert_eq!(user_count(&state), 3);
        assert!(state.merge_history(full_rescan).is_empty());
    }

    #[test]
    fn steer_consecutive_user_messages_and_synthetic_turn_ids_reconcile() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("local-1", Some("live-turn-1"), "start"));
        state.item(user("local-2", Some("live-turn-1"), "steer"));

        let history = vec![
            user("native-u1", Some("turn-1"), "start"),
            user("native-u2", Some("turn-1"), "steer"),
            assistant("native-a1", Some("turn-1"), "handled both"),
        ];
        let events = state.merge_history(history.clone());
        assert_eq!(events.len(), 3);
        assert_eq!(user_count(&state), 2);
        assert_eq!(state.items.len(), 3);
        assert_eq!(state.items[0].id, "local-1");
        assert_eq!(state.items[1].id, "local-2");
        assert_eq!(state.items[0].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(state.items[1].turn_id.as_deref(), Some("turn-1"));
        assert!(state.merge_history(history).is_empty());
    }

    #[test]
    fn detach_rescan_preserves_live_turn_end_metadata_when_history_omits_it() {
        let mut state = Timeline::new(new_summary("claude", "c1", "c1".into(), None));
        let usage = TokenUsage {
            input: Some(100),
            cached_input: None,
            output: Some(25),
            reasoning: None,
            context_used: Some(125),
            context_window: Some(200_000),
        };
        state.item(ItemDraft {
            id: "u1".into(),
            ts: Some(1000),
            turn_id: Some("t1".into()),
            kind: ItemKind::UserMessage {
                content: vec![ContentBlock::Text { text: "hi".into() }],
            },
        });
        state.item(ItemDraft::turn_end(
            "t1",
            StopReason::EndTurn,
            Some(2000),
            Some(320),
            Some(usage.clone()),
        ));

        let events = state.merge_history(vec![
            user("u1", Some("t1"), "hi"),
            ItemDraft::turn_end("t1", StopReason::EndTurn, None, None, None),
        ]);
        assert!(events.is_empty());
        assert_eq!(state.items[0].ts, Some(1000));
        assert_eq!(state.items[1].ts, Some(2000));
        assert!(matches!(
            &state.items[1].kind,
            ItemKind::TurnEnd {
                duration_ms: Some(320),
                usage: Some(u),
                ..
            } if *u == usage
        ));
    }

    #[test]
    fn updating_earlier_error_turn_end_does_not_overwrite_latest_idle_status() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(user("u1", Some("t1"), "first"));
        state.item(ItemDraft::turn_end(
            "t1",
            StopReason::Error,
            Some(1000),
            None,
            None,
        ));
        state.item(user("u2", Some("t2"), "second"));
        state.item(ItemDraft::turn_end(
            "t2",
            StopReason::EndTurn,
            Some(2000),
            Some(50),
            None,
        ));
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Idle);

        state.merge_history(vec![
            user("u1", Some("t1"), "first"),
            ItemDraft::turn_end("t1", StopReason::Error, Some(1000), Some(12), None),
            user("u2", Some("t2"), "second"),
            ItemDraft::turn_end("t2", StopReason::EndTurn, Some(2000), Some(50), None),
        ]);
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Idle);
    }

    #[test]
    fn live_reused_turn_end_id_still_marks_thread_idle() {
        let mut state = Timeline::new(new_summary("codex", "t1", "t1".into(), None));
        state.item(ItemDraft::turn_end(
            "end",
            StopReason::EndTurn,
            Some(1000),
            None,
            None,
        ));
        state.item(ItemDraft::turn_end(
            "interrupt",
            StopReason::Cancelled,
            Some(1500),
            None,
            None,
        ));
        state.status = ThreadStatus::Running;
        state.update_status();
        assert_eq!(state.summary.status, ThreadStatus::Running);

        state.item(ItemDraft::turn_end(
            "end",
            StopReason::EndTurn,
            Some(2000),
            Some(40),
            None,
        ));
        state.update_status();
        assert_eq!(state.status, ThreadStatus::Idle);
        assert_eq!(state.summary.status, ThreadStatus::Idle);
    }

    /// A session that does nothing; a stuck one never finishes detaching.
    struct Quiet {
        stuck: bool,
    }

    #[verre_agent_api::async_trait]
    impl Session for Quiet {
        fn native_id(&self) -> &str {
            "c1"
        }

        async fn send(&self, _: Vec<ContentBlock>) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn set_option(&self, _: &str, _: &str) -> Result<Vec<ConfigOption>> {
            unreachable!()
        }

        async fn respond(&self, _: &str, _: RequestResolution) -> Result<()> {
            Ok(())
        }

        async fn detach(&self) {
            if self.stuck {
                std::future::pending::<()>().await;
            }
        }

        fn wire_log(&self) -> Arc<verre_agent_api::WireLog> {
            Arc::new(verre_agent_api::WireLog::new(1024))
        }
    }

    fn test_core() -> (tempfile::TempDir, Arc<Core>) {
        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        (root, Core::new(home, crate::registry::Registry::default()))
    }

    /// A thread with a session attached, and the generation its events carry.
    fn attached(core: &Arc<Core>) -> (Arc<Thread>, u64) {
        attached_to(core, Quiet { stuck: false })
    }

    fn attached_to(core: &Arc<Core>, session: Quiet) -> (Arc<Thread>, u64) {
        let mut state = Timeline::new(new_summary("antigravity", "c1", "c1".into(), None));
        state.session = Some(Arc::new(session));
        state.summary.live = true;
        let generation = state.generation;
        (Arc::new(Thread::new(core, state)), generation)
    }

    fn options(ids: &[&str], model: &str) -> Vec<ConfigOption> {
        ids.iter()
            .map(|id| {
                let (category, value) = if *id == "model" {
                    ("model", model)
                } else {
                    ("other", "default")
                };
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": id, "category": category, "currentValue": value,
                    "choices": [
                        {"name": "Pro", "value": "pro"},
                        {"name": "Flash", "value": "flash"},
                        {"name": "Default", "value": "default"}
                    ]
                }))
                .unwrap()
            })
            .collect()
    }

    fn remembered(core: &Core) -> Vec<String> {
        let options = core.store.thread_options("antigravity:c1").unwrap();
        options
            .unwrap_or_default()
            .into_iter()
            .map(|option| option.id)
            .collect()
    }

    fn confirm(thread: &Thread, generation: u64, turn: &str, stop_reason: StopReason) {
        let end = ItemDraft::turn_end(turn, stop_reason, None, None, None);
        let end_item_id = end.id.clone();
        thread.handle(generation, SessionEvent::Item(end));
        thread.handle(generation, SessionEvent::TurnConfirmed { end_item_id });
    }

    #[tokio::test]
    async fn listing_decides_resumability_only_while_no_session_is_attached() {
        let (_root, core) = test_core();
        let mut listed = new_summary("antigravity", "c1", "c1".into(), None);
        listed.resumable = false;
        let thread = Thread::new(&core, Timeline::new(listed.clone()));
        listed.resumable = true;
        thread.apply_listing(&listed);
        assert!(thread.state.lock().unwrap().summary.resumable);
        listed.resumable = false;
        thread.apply_listing(&listed);
        assert!(!thread.state.lock().unwrap().summary.resumable);

        let (live, _) = attached(&core);
        live.apply_listing(&listed);
        assert!(live.state.lock().unwrap().summary.resumable);
    }

    #[tokio::test]
    async fn fewer_options_are_remembered_only_after_a_confirmed_turn() {
        let (_root, core) = test_core();
        let all = ["model", "thought_level", "mode"];
        let full = options(&all, "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();

        // The same options with other values are remembered at once.
        let (thread, generation) = attached(&core);
        let switched = options(&all, "flash");
        thread.handle(generation, SessionEvent::Options(switched.clone()));
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(switched.clone())
        );

        // Fewer options are shown but not remembered. Neither a turn end the agent did not confirm
        // (an ACP load can produce one) nor a failed turn it confirms counts. Later reports are
        // compared with what the thread showed before the first partial list, even if the cache
        // changed in the meantime. When the session ends the thread shows and remembers that again.
        let partial = options(&["mode"], "");
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        assert_eq!(thread.state.lock().unwrap().options, partial);
        thread.handle(
            generation,
            SessionEvent::Item(ItemDraft::turn_end(
                "t1",
                StopReason::EndTurn,
                None,
                None,
                None,
            )),
        );
        confirm(&thread, generation, "t0", StopReason::Error);
        confirm(&thread, generation, "t0b", StopReason::Cancelled);
        assert_eq!(remembered(&core), all);
        core.store
            .set_thread_options("antigravity:c1", &partial)
            .unwrap();
        thread.handle(
            generation,
            SessionEvent::Options(options(&["thought_level", "mode"], "")),
        );
        assert_eq!(remembered(&core), ["mode"]);
        thread.handle(generation, SessionEvent::Closed { error: None });
        {
            let state = thread.state.lock().unwrap();
            assert_eq!(state.options, switched);
            assert!(!state.options_dirty && state.options_before.is_none());
        }
        assert!(thread.options_reported());
        assert_eq!(remembered(&core), all);

        // A turn the agent confirms after them makes them the thread's options.
        let (thread, generation) = attached(&core);
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        assert_eq!(remembered(&core), all);
        confirm(&thread, generation, "t2", StopReason::EndTurn);
        assert_eq!(remembered(&core), ["mode"]);

        // A confirmation covers only the options it was shown with.
        thread.handle(generation, SessionEvent::Options(full.clone()));
        assert_eq!(remembered(&core), all);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "pro")),
        );
        assert_eq!(remembered(&core), all);
    }

    #[tokio::test]
    async fn vouched_options_may_offer_fewer() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options(
                "antigravity:c1",
                &options(&["model", "thought_level", "mode"], "pro"),
            )
            .unwrap();
        let (thread, generation) = attached(&core);
        let switched = options(&["model", "mode"], "flash");
        thread.state.lock().unwrap().vouched_options = Some((generation, switched.clone()));
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        assert_eq!(remembered(&core), ["model", "thought_level", "mode"]);
        thread.handle(generation, SessionEvent::Options(switched));
        assert_eq!(remembered(&core), ["model", "mode"]);
    }

    #[tokio::test]
    async fn a_vouch_still_counts_when_the_session_ends_before_it_is_written() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options("antigravity:c1", &options(&["model", "mode"], "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        let partial = options(&["mode"], "");
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        thread.state.lock().unwrap().vouch_confirmed(generation);
        thread.handle(generation, SessionEvent::Closed { error: None });
        assert_eq!(thread.state.lock().unwrap().options, partial);
        assert_eq!(remembered(&core), ["mode"]);
    }

    #[tokio::test]
    async fn releasing_shows_earlier_options_before_the_agent_detaches() {
        let (_root, core) = test_core();
        let full = options(&["model", "mode"], "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();
        let (thread, generation) = attached_to(&core, Quiet { stuck: true });
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        let release = thread.release(Release::Detach { force: false });
        assert!(tokio::time::timeout(Duration::from_millis(50), release)
            .await
            .is_err());
        assert_eq!(thread.state.lock().unwrap().options, full);
        assert_eq!(remembered(&core), ["model", "mode"]);
    }

    #[tokio::test]
    async fn starting_options_are_cached_unless_the_session_offered_more_since() {
        let (_root, core) = test_core();
        let cached = |key: &str| {
            core.home
                .read_state(|state| state.options.get(key).map(|cached| cached.options.len()))
        };
        let started = |ids: &[&str]| AgentOptionsResult {
            options: options(ids, "pro"),
            commands: Vec::new(),
            needs_session: false,
        };

        let (thread, generation) = attached(&core);
        thread.state.lock().unwrap().initial_options = Some(("a".into(), started(&["mode"])));
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "pro")),
        );
        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(cached("a"), None);

        let (thread, generation) = attached(&core);
        thread.state.lock().unwrap().initial_options = Some(("b".into(), started(&["mode"])));
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(cached("b"), Some(1));
    }

    #[tokio::test]
    async fn saved_choices_are_forgotten_only_when_a_confirmed_session_lacks_them() {
        let (_root, core) = test_core();
        let saved = |id: &str| {
            core.home.read_state(|state| {
                state
                    .threads
                    .get("antigravity:c1")
                    .and_then(|overlay| overlay.options.get(id).cloned())
            })
        };
        for (id, value) in [
            ("model", "pro"),
            ("thought_level", "high"),
            ("effort", "max"),
        ] {
            Thread::save_option(&core, "antigravity:c1", id, value).unwrap();
        }
        let (thread, generation) = attached(&core);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "mode"], "flash")),
        );
        thread.state.lock().unwrap().unapplied_choices = vec![
            ("model".into(), "pro".into()),
            ("thought_level".into(), "low".into()),
            ("effort".into(), "max".into()),
        ];
        thread.remember_options(&core);
        assert_eq!(saved("effort").as_deref(), Some("max"));

        confirm(&thread, generation, "t1", StopReason::EndTurn);
        assert_eq!(saved("model").as_deref(), Some("pro"));
        assert_eq!(saved("thought_level").as_deref(), Some("high"));
        assert_eq!(saved("effort"), None);
    }

    #[tokio::test]
    async fn a_choice_saved_again_before_a_confirmation_is_written_stays() {
        let (_root, core) = test_core();
        Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
        let (thread, generation) = attached(&core);
        thread.handle(generation, SessionEvent::Options(options(&["mode"], "")));
        let initial = {
            let mut state = thread.state.lock().unwrap();
            state.unapplied_choices = vec![("model".into(), "pro".into())];
            state.vouch_confirmed(generation)
        };
        {
            let _write = thread.options_write.lock().unwrap();
            Thread::save_option(&core, "antigravity:c1", "model", "pro").unwrap();
            thread
                .state
                .lock()
                .unwrap()
                .unapplied_choices
                .retain(|(id, _)| id != "model");
        }
        thread.turn_confirmed(&core, generation, initial);
        let saved = core.home.read_state(|state| {
            state
                .threads
                .get("antigravity:c1")
                .and_then(|overlay| overlay.options.get("model").cloned())
        });
        assert_eq!(saved.as_deref(), Some("pro"));
    }

    #[tokio::test]
    async fn a_confirmed_list_is_what_later_reports_are_compared_with() {
        let (_root, core) = test_core();
        let all = ["model", "thought_level", "mode"];
        core.store
            .set_thread_options("antigravity:c1", &options(&all, "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        let two = options(&["model", "mode"], "pro");
        thread.handle(generation, SessionEvent::Options(two.clone()));
        assert_eq!(remembered(&core), all);
        let _ = thread.state.lock().unwrap().vouch_confirmed(generation);
        let mut changed = two;
        changed[1].current_value = "flash".into();
        thread.handle(generation, SessionEvent::Options(changed.clone()));
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(changed)
        );
    }

    #[tokio::test]
    async fn earlier_options_shown_again_keep_what_the_session_showed() {
        let (_root, core) = test_core();
        let full = options(&["model", "thought_level", "mode"], "pro");
        core.store
            .set_thread_options("antigravity:c1", &full)
            .unwrap();
        let shown = |thread: &Thread| thread.state.lock().unwrap().options.clone();

        // The pickers the session showed stay as it reported them; the others come back.
        let (thread, generation) = attached(&core);
        let mut partial = options(&["mode"], "");
        partial[0].current_value = "flash".into();
        partial[0].choices.retain(|choice| choice.value != "pro");
        Thread::save_option(&core, "antigravity:c1", "mode", "flash").unwrap();
        thread.handle(generation, SessionEvent::Options(partial.clone()));
        thread.handle(generation, SessionEvent::Closed { error: None });
        let mut expected = full;
        expected[2] = partial[0].clone();
        assert_eq!(shown(&thread), expected);
        assert_eq!(
            core.store.thread_options("antigravity:c1").unwrap(),
            Some(expected.clone())
        );

        // A saved choice the session refused is not shown as if it applied.
        let (thread, generation) = attached(&core);
        let mut refused = options(&["mode"], "");
        refused[0]
            .choices
            .retain(|choice| choice.value == "default");
        thread.handle(generation, SessionEvent::Options(refused.clone()));
        thread.handle(generation, SessionEvent::Closed { error: None });
        expected[2] = refused[0].clone();
        assert_eq!(shown(&thread), expected);
    }

    #[tokio::test]
    async fn a_changed_catalog_is_remembered_as_reported() {
        let (_root, core) = test_core();
        core.store
            .set_thread_options("antigravity:c1", &options(&["model", "sandbox"], "pro"))
            .unwrap();
        let (thread, generation) = attached(&core);
        thread.handle(
            generation,
            SessionEvent::Options(options(&["model", "permissions"], "pro")),
        );
        assert_eq!(remembered(&core), ["model", "permissions"]);
    }
}
