//! Creating a task worktree. The rule behind every step: once anything could be in the folder,
//! Shipment removes nothing. It leaves the folder, the record and the branch, and the error names
//! them. "Git did not answer" is an error, never "no".

use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use verre_agent_api::{
    process::{Process, SpawnSpec},
    AgentError, Result, WireLog,
};

use crate::{
    bad_request, files, internal,
    workspace::{git_program, Repository},
};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// For the Git calls that change a reference.
const GIT_LIMIT: Duration = Duration::from_secs(300);
/// For the worktree add, which fills the folder and runs the hook; a large project takes longer.
const ADD_LIMIT: Duration = Duration::from_secs(900);
const GIT_LIMIT_VAR: &str = "SHIPMENT_WORKTREE_GIT_TIMEOUT_MS";
const LOCK_WAIT: Duration = Duration::from_secs(60);
const LOCK_WAIT_VAR: &str = "SHIPMENT_WORKTREE_LOCK_WAIT_MS";
/// How long ending a timed out Git may take before the request goes on without waiting.
const STOP_LIMIT: Duration = Duration::from_secs(10);
const SUFFIX_LIMIT: u32 = 1000;
const BRANCH_FALLBACK: &str = "task";
const BRANCH_SLUG_LIMIT: usize = 50;
const NOT_A_PROJECT: &str = "This folder is not a Git project, so it cannot get a worktree";
const RECORD: &str = "its worktree record";
const OUTER_FOLDER: &str = "shipment-worktrees";
/// How often a folder that vanished between two steps is made again.
const REMAKE_LIMIT: u32 = 8;
/// A folder Windows is still deleting answers "permission denied" or "not found" for a moment.
const SETTLE_PAUSE: Duration = Duration::from_millis(10);

/// A limit in milliseconds from `var`, but only in builds with debug assertions (the tests).
fn limit(default: Duration, var: &str) -> Duration {
    if cfg!(debug_assertions) {
        if let Some(ms) = env::var(var).ok().and_then(|text| text.parse().ok()) {
            return Duration::from_millis(ms);
        }
    }
    default
}

type Locks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;

/// Held while a request changes a project's branches, worktrees or worktree folders.
#[must_use]
pub(crate) struct ProjectGuard {
    _guard: OwnedMutexGuard<()>,
}

/// One async lock per project, keyed by its canonical shared Git folder. Every request that
/// changes a project's worktrees takes it. Waiting for it ends after `wait` with a plain error.
pub(crate) async fn lock_project(shared_git_dir: &Path, wait: Duration) -> Result<ProjectGuard> {
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let key = path_key(shared_git_dir);
    let lock = {
        let mut locks = LOCKS.get_or_init(Locks::default).lock().unwrap();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(key).or_default())
    };
    match tokio::time::timeout(wait, lock.lock_owned()).await {
        Ok(guard) => Ok(ProjectGuard { _guard: guard }),
        Err(_) => Err(bad_request(
            "Another worktree is being created in this project. Try again in a moment",
        )),
    }
}

pub(crate) struct Made {
    pub path: PathBuf,
    pub branch: String,
    /// Set when the worktree exists but the project's post-checkout hook did not run well, or an
    /// earlier try of this request left something in place.
    pub warning: Option<String>,
}

/// Creates a new worktree and branch beside the project that contains `cwd`.
pub(crate) async fn create(cwd: &Path, title: &str) -> Result<Made> {
    if !cwd.is_absolute() {
        return Err(bad_request(format!(
            "The project folder must be given as an absolute path, but it is {}",
            cwd.display()
        )));
    }
    git_program()?;
    let Some(found) = Repository::discover(cwd).await? else {
        return Err(refused_folder(cwd).await);
    };
    let listed = found.worktrees().await?;
    let main_root = PathBuf::from(listed.main_root.ok_or_else(|| bad_request(NOT_A_PROJECT))?);
    let shared = check_work_tree(&found, &main_root).await?;
    let (Some(parent), Some(name)) = (main_root.parent(), main_root.file_name()) else {
        return Err(bad_request(
            "This project folder has no parent folder for worktrees",
        ));
    };
    let outer = parent.join(OUTER_FOLDER);
    let container = outer.join(name);

    let _held = lock_project(&shared, limit(LOCK_WAIT, LOCK_WAIT_VAR)).await?;
    check_folders(&[&outer, &container]).await?;
    let main = Repository::at(main_root);
    let (commit, taken, recorded) =
        tokio::try_join!(head_commit(&main), local_branches(&main), records(&main))?;
    // A user branch called shipment stops Git from making any branch named shipment/....
    let prefix = if taken.contains("shipment") {
        "shipment-tasks/"
    } else {
        "shipment/"
    };
    let recorded = Arc::new(recorded);

    let base = branch_slug(title);
    let mut abandoned = Vec::new();
    for n in 1..=SUFFIX_LIMIT {
        let tail = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let branch = format!("{prefix}{tail}");
        let folder = container.join(&tail);
        let blocked = branch_blocked(&taken, &branch.to_lowercase())
            || folder_taken(&folder, &recorded)
                .await
                .map_err(|error| with_left(error, &abandoned))?;
        if blocked {
            continue;
        }
        if !claim_branch(&main, &branch, &commit)
            .await
            .map_err(|error| with_left(error, &abandoned))?
        {
            continue;
        }
        let mut claim = Claim {
            main: &main,
            branch,
            commit: &commit,
            folder,
            container: &container,
            made_outer: false,
            made_container: false,
            made_folder: false,
            abandoned: Vec::new(),
        };
        match claim.make_folders().await {
            Ok(true) => {
                claim.abandoned = std::mem::take(&mut abandoned);
                return claim.add().await;
            }
            Ok(false) => abandoned.extend(claim.undo().await),
            Err(error) => {
                abandoned.extend(claim.undo().await);
                return Err(bad_request(compose(&error.to_string(), &abandoned)));
            }
        }
    }
    Err(bad_request(compose(
        "Could not find a free branch name for this task",
        &abandoned,
    )))
}

/// Git cannot hold both `a/b` and `a`, so a user branch below or above the name blocks it.
fn branch_blocked(taken: &HashSet<String>, branch: &str) -> bool {
    taken.contains(branch)
        || taken.iter().any(|other| {
            other
                .strip_prefix(branch)
                .is_some_and(|rest| rest.starts_with('/'))
                || branch
                    .strip_prefix(other.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// Why Git would not open the folder: another user owns it, or it is not a project.
async fn refused_folder(cwd: &Path) -> AgentError {
    if cwd.is_dir() {
        let probe = Repository::at(cwd.to_path_buf());
        if let Ok((_, _, errors)) = probe
            .answer(&["rev-parse", "--show-toplevel"], 4096, LOOKUP_TIMEOUT)
            .await
        {
            if errors.contains("dubious ownership") {
                return bad_request(format!(
                    "Git will not open {} because the folder belongs to another user. Git says:\n{}",
                    cwd.display(),
                    errors.trim()
                ));
            }
        }
    }
    bad_request(NOT_A_PROJECT)
}

/// What this request has claimed so far, and the commit its branch was made at.
struct Claim<'a> {
    main: &'a Repository,
    branch: String,
    commit: &'a str,
    folder: PathBuf,
    /// The folder of this project inside `shipment-worktrees`, which is its parent.
    container: &'a Path,
    made_outer: bool,
    made_container: bool,
    made_folder: bool,
    /// What earlier, abandoned tries of this request left in place.
    abandoned: Vec<String>,
}

impl Claim<'_> {
    fn branch_item(&self) -> String {
        format!("the branch {}", self.branch)
    }

    fn folder_item(&self) -> String {
        format!("the folder {}", self.folder.display())
    }

    /// An error that names everything this request left in place, whatever the cause.
    fn refusal(&self, reason: &str) -> AgentError {
        let mut left = vec![self.folder_item(), RECORD.to_string(), self.branch_item()];
        left.extend(self.abandoned.iter().cloned());
        bad_request(compose(reason, &left))
    }

    fn outer(&self) -> &Path {
        self.container.parent().unwrap_or(self.container)
    }

    /// Makes `shipment-worktrees`, the project's folder in it and the worktree folder, as far as
    /// they are missing. `Ok(false)` means someone else already has the worktree folder; it is
    /// theirs and is never touched.
    async fn make_folders(&mut self) -> Result<bool> {
        let levels = [
            self.outer().to_path_buf(),
            self.container.to_path_buf(),
            self.folder.clone(),
        ];
        let (made, failure) = blocking(move || make_levels(&levels)).await?;
        [self.made_outer, self.made_container, self.made_folder] = made;
        let Some((path, error)) = failure else {
            return Ok(self.made_folder);
        };
        Err(bad_request(match error {
            None => is_a_file(&path),
            Some(error) if error.kind() == io::ErrorKind::PermissionDenied => format!(
                "Shipment could not make the folder {}: permission denied. Check that you may \
                 write there",
                path.display()
            ),
            Some(error) => format!(
                "Shipment could not make the folder {}: {error}",
                path.display()
            ),
        }))
    }

    /// Undoes the claim. It removes the folder only if this request made it, it is empty and no
    /// worktree record is on it, then the two folders above it the same way, and the branch only
    /// if it still points at its commit and no worktree record is on it. A link or file that took
    /// the place of one of them is left and named. Returns what is left in place.
    async fn undo(&self) -> Vec<String> {
        let Ok(list) = self.main.worktrees().await else {
            return vec![self.folder_item(), RECORD.to_string(), self.branch_item()];
        };
        let key = path_key(&self.folder);
        let mut left = Vec::new();
        let record_here = list
            .worktrees
            .iter()
            .any(|worktree| path_key(Path::new(&worktree.path)) == key);
        if record_here {
            left.push(self.folder_item());
            left.push(RECORD.to_string());
        } else {
            let mut ours = Vec::new();
            for (made, path) in [
                (self.made_folder, self.folder.as_path()),
                (self.made_container, self.container),
                (self.made_outer, self.outer()),
            ] {
                if made {
                    ours.push(path.to_path_buf());
                }
            }
            let folder = self.folder.clone();
            let kept = blocking(move || {
                for path in ours {
                    match remove_empty_dir(&path) {
                        Removal::Gone => {}
                        Removal::Foreign => return Some(path),
                        Removal::Kept => return (path == folder).then_some(path),
                    }
                }
                None
            })
            .await;
            match kept {
                Ok(Some(path)) => left.push(format!("the folder {}", path.display())),
                Ok(None) => {}
                Err(_) => left.push(self.folder_item()),
            }
        }
        let used = list
            .worktrees
            .iter()
            .any(|worktree| worktree.branch.as_deref() == Some(self.branch.as_str()));
        let reference = format!("refs/heads/{}", self.branch);
        let args = ["update-ref", "-d", &reference, self.commit];
        let deleted = !used
            && matches!(
                run_changing(self.main.root(), &args, limit(GIT_LIMIT, GIT_LIMIT_VAR)).await,
                Ok(Ran::Done)
            );
        if !deleted {
            left.push(self.branch_item());
        }
        left
    }

    /// Runs one plain `git worktree add` and reads the outcome from Git's record.
    async fn add(self) -> Result<Made> {
        let folder_arg = self.folder.to_string_lossy().into_owned();
        let args = ["worktree", "add", &folder_arg, &self.branch];
        let ran = match run_changing(self.main.root(), &args, limit(ADD_LIMIT, GIT_LIMIT_VAR)).await
        {
            Ok(ran) => ran,
            Err(error) => {
                return Err(self.refusal(&format!(
                    "Git could not be run to make the worktree: {error}"
                )))
            }
        };
        let Ok(list) = self.main.worktrees().await else {
            return Err(self.unanswered("for the worktree record"));
        };
        let key = path_key(&self.folder);
        let ours = list.worktrees.iter().any(|worktree| {
            path_key(Path::new(&worktree.path)) == key
                && worktree.branch.as_deref() == Some(self.branch.as_str())
        });
        let late = match (ran, ours) {
            (Ran::Done, true) => None,
            (Ran::Done, false) => {
                return Err(self.refusal(
                    "Git said the worktree was made, but its record for this folder is not on \
                     this task's branch, so Shipment did not use it",
                ))
            }
            (Ran::Failed(exit), false) => {
                let mut left = self.undo().await;
                left.extend(self.abandoned.iter().cloned());
                let reason = format!(
                    "Git could not make the worktree: {}",
                    exit.git_reason(&self.branch)
                );
                return Err(bad_request(compose(&reason, &left)));
            }
            (Ran::TimedOut { stopped }, false) => {
                return Err(self.refusal(&took_too_long(stopped)));
            }
            (Ran::Failed(exit), true) => Some(Late {
                git: format!(
                    "Git could not make the worktree: {}",
                    exit.git_reason(&self.branch)
                ),
                hook: format!("failed ({})", exit.hook_reason(&self.branch)),
            }),
            (Ran::TimedOut { stopped }, true) => Some(Late {
                git: took_too_long(stopped),
                hook: format!("took too long{}", stop_note(stopped)),
            }),
        };
        let mut notes = Vec::new();
        if let Some(late) = late {
            // Git writes the new worktree's index once the folder is filled, just before the hook.
            let Ok(files) = self.git_files().await else {
                return Err(self.unanswered("where the worktree's own files are"));
            };
            if !files.index {
                return Err(self.refusal(&late.git));
            }
            notes.push(self.hook_note(&late.hook, files.lock));
        }
        if !self.abandoned.is_empty() {
            notes.push(format!(
                "An earlier try of this task left in place: {}",
                self.abandoned.join(", ")
            ));
        }
        Ok(Made {
            path: files::normalize(&self.folder),
            branch: self.branch,
            warning: (!notes.is_empty()).then(|| notes.join(". ")),
        })
    }

    /// What the user reads when the project's post-checkout hook failed or was stopped. The
    /// folder is filled and its index written by then, so the project's files are in place.
    fn hook_note(&self, how: &str, lock: Option<PathBuf>) -> String {
        let mut note = format!(
            "The project's files are in place, but its post-checkout hook {how}, so what the hook \
             sets up may be missing or incomplete"
        );
        if let Some(lock) = lock {
            note.push_str(&format!(
                ". The hook left the file {} behind, and Git commands in this folder will fail \
                 until that file is removed, which is safe only once Git has ended. Shipment did \
                 not remove it",
                lock.display()
            ));
        }
        note
    }

    fn unanswered(&self, what: &str) -> AgentError {
        self.refusal(&format!(
            "Git did not answer when Shipment asked it {what}, so Shipment cannot tell what the \
             worktree command did"
        ))
    }

    /// Whether the new worktree's own index file and `index.lock` exist. Git writes the index once
    /// the folder is filled, before the post-checkout hook runs. Git is asked where they are,
    /// because it renames its record folder when the name is taken.
    async fn git_files(&self) -> Result<GitFiles> {
        let folder = Repository::at(self.folder.clone());
        let args = [
            "rev-parse",
            "--git-path",
            "index",
            "--git-path",
            "index.lock",
        ];
        let (code, out, _) = folder.answer(&args, 4096, LOOKUP_TIMEOUT).await?;
        let text = String::from_utf8_lossy(&out).into_owned();
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let (Some(index), Some(lock), 0) = (lines.next(), lines.next(), code) else {
            return Err(internal("Git could not say where the index is"));
        };
        let (index, lock) = (self.folder.join(index), self.folder.join(lock));
        blocking(move || GitFiles {
            index: index.is_file(),
            lock: lock.is_file().then_some(lock),
        })
        .await
    }
}

/// An add that failed or ran out of time after Git recorded the worktree: what to say if Git
/// stopped before it filled the folder, and what to say if only the hook is left.
struct Late {
    git: String,
    hook: String,
}

struct GitFiles {
    index: bool,
    lock: Option<PathBuf>,
}

fn took_too_long(stopped: bool) -> String {
    format!(
        "Git took too long to make the worktree{}",
        stop_note(stopped)
    )
}

/// How a timed out Git ended, said only as far as it is known.
fn stop_note(stopped: bool) -> &'static str {
    if stopped {
        " and was stopped"
    } else {
        ", and Shipment could not confirm that it ended"
    }
}

/// An error that also names what earlier, abandoned tries of this request left in place.
fn with_left(error: AgentError, left: &[String]) -> AgentError {
    if left.is_empty() {
        error
    } else {
        AgentError::new(error.code, compose(&error.message, left))
    }
}

/// `reason`, then everything left in place when there is anything.
fn compose(reason: &str, left: &[String]) -> String {
    if left.is_empty() {
        reason.to_string()
    } else {
        format!(
            "{reason}. Shipment removed nothing it could not prove was its own and left: {}",
            left.join(", ")
        )
    }
}

async fn claim_branch(main: &Repository, branch: &str, commit: &str) -> Result<bool> {
    let args = ["branch", branch, commit];
    match run_changing(main.root(), &args, limit(GIT_LIMIT, GIT_LIMIT_VAR)).await? {
        Ran::Done => Ok(true),
        Ran::Failed(exit) => {
            if local_branches(main).await?.contains(&branch.to_lowercase()) {
                Ok(false)
            } else {
                Err(bad_request(format!(
                    "Git could not make the branch {branch}: {}",
                    exit.git_reason(branch)
                )))
            }
        }
        Ran::TimedOut { stopped } => Err(bad_request(format!(
            "Git took too long to make the branch {branch}{}. Nothing was removed; if the \
             branch exists it was left in place",
            stop_note(stopped)
        ))),
    }
}

enum Ran {
    Done,
    Failed(Exit),
    /// Git ran out of time. `stopped` is set only when ending it was confirmed.
    TimedOut {
        stopped: bool,
    },
}

/// How a Git that changes something ended with an error: its exit status as text, and the last
/// lines it (and the hooks it started) wrote to their error output.
struct Exit {
    status: String,
    lines: Vec<String>,
    /// The first line Git printed, known only when `exit_detail` kept everything that was printed.
    first: Option<String>,
}

/// `Process::exit_detail` keeps this many of the last lines.
const DETAIL_LINES: usize = 8;

impl Exit {
    /// `Process::exit_detail` gives " (status)" on its first line, then the output lines.
    fn new(status: std::process::ExitStatus, detail: &str) -> Self {
        let raw: Vec<&str> = detail.lines().skip(1).collect();
        let first = raw
            .first()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty() && raw.len() < DETAIL_LINES)
            .map(String::from);
        Self {
            status: status.to_string(),
            first,
            lines: detail
                .lines()
                .skip(1)
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(String::from)
                .collect(),
        }
    }

    /// Git's own reason: its first `fatal:` or `error:` line, else its first line that is not a
    /// hint or a progress line, else the exit status.
    fn git_reason(&self, branch: &str) -> String {
        let said = || self.said(branch).filter(|line| !line.starts_with("hint:"));
        said()
            .find(|line| line.starts_with("fatal:") || line.starts_with("error:"))
            .or_else(|| said().next())
            .unwrap_or(&self.status)
            .clone()
    }

    /// The hook's own last line, which is the last one that is not Git's progress line, or the
    /// exit status when the hook said nothing.
    fn hook_reason(&self, branch: &str) -> String {
        self.said(branch).last().unwrap_or(&self.status).clone()
    }

    /// What was printed without Git's own progress lines. Git's first line, in any language,
    /// holds the branch in quotes; only that very first line counts as progress, because a
    /// later line that names the branch is the hook's own.
    fn said<'a>(&'a self, branch: &str) -> impl Iterator<Item = &'a String> {
        let quoted = format!("'{branch}'");
        let skip = usize::from(
            self.first
                .as_ref()
                .is_some_and(|first| first.contains(&quoted) && self.lines.first() == Some(first)),
        );
        self.lines
            .iter()
            .skip(skip)
            .filter(|line| !is_progress(line))
    }
}

/// What `git worktree add` itself prints around the checkout and the hook.
fn is_progress(line: &str) -> bool {
    ["Preparing worktree", "HEAD is now at", "Updating files:"]
        .iter()
        .any(|start| line.starts_with(start))
}

/// Runs a git command that changes something, with a time limit. It gets no option or variable
/// a hook or filter could notice, so a plain `git worktree add` is what runs. On a timeout the
/// whole process tree is ended (waiting for that is itself limited).
async fn run_changing(cwd: &Path, args: &[&str], limit: Duration) -> Result<Ran> {
    let mut spec = SpawnSpec::new(git_program()?);
    spec.cwd = Some(cwd.to_path_buf());
    spec.args = args.iter().map(Into::into).collect();
    spec.env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    spec.env_remove = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    let (process, output) =
        Process::spawn(spec, Arc::new(WireLog::new(16 * 1024))).map_err(internal)?;
    drop(output);
    process.close_stdin();
    match tokio::time::timeout(limit, process.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(Ran::Done),
        Ok(Ok(status)) => Ok(Ran::Failed(Exit::new(status, &process.exit_detail().await))),
        Ok(Err(error)) => Err(internal(error)),
        Err(_) => {
            let stopped = matches!(
                tokio::time::timeout(STOP_LIMIT, process.kill()).await,
                Ok(Ok(_))
            );
            Ok(Ran::TimedOut { stopped })
        }
    }
}

/// The reason in the error output of a lookup (raw text, in English): Git's first `fatal:` or
/// `error:` line, else its first line that is not a hint.
fn lookup_reason(errors: &str) -> String {
    let said = || {
        errors
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("hint:"))
    };
    said()
        .find(|line| line.starts_with("fatal:") || line.starts_with("error:"))
        .or_else(|| said().next())
        .unwrap_or("it gave no reason")
        .to_string()
}

/// Checks that this is an ordinary work tree and returns the canonical shared Git folder. A
/// submodule, a project with its Git folder elsewhere and a bare repository are refused.
async fn check_work_tree(found: &Repository, main_root: &Path) -> Result<PathBuf> {
    let work = found.root().to_path_buf();
    let dot_git = work.join(".git");
    let (meta, text) = blocking({
        let dot_git = dot_git.clone();
        move || (fs::symlink_metadata(&dot_git), fs::read_to_string(&dot_git))
    })
    .await?;
    let meta = meta.map_err(internal)?;
    if meta.is_symlink() {
        return Err(bad_request(format!(
            "The .git of {} is a link, so Shipment will not make a worktree for it",
            work.display()
        )));
    }
    if !meta.is_dir() {
        let args = ["rev-parse", "--show-superproject-working-tree"];
        let (code, out, _) = found.answer(&args, 4096, LOOKUP_TIMEOUT).await?;
        if code == 0 && !out.trim_ascii().is_empty() {
            return Err(bad_request(format!(
                "{} is a submodule of another project, so Shipment will not make a worktree for it",
                work.display()
            )));
        }
        let text = text.unwrap_or_default();
        let git_folder = text.trim().strip_prefix("gitdir:").unwrap_or("").trim();
        let linked = Path::new(git_folder).parent().and_then(Path::file_name);
        if linked != Some("worktrees".as_ref()) {
            let kept = if git_folder.is_empty() {
                "kept in a way Shipment does not know".to_string()
            } else {
                format!("kept elsewhere ({git_folder})")
            };
            return Err(bad_request(format!(
                "The Git folder of {} is {kept}, so Shipment will not make a worktree for it",
                work.display()
            )));
        }
    }
    let main_git = main_root.join(".git");
    match blocking(move || fs::canonicalize(main_git).ok().filter(|git| git.is_dir())).await? {
        Some(git) => Ok(files::display_path(git)),
        None => Err(bad_request(format!(
            "{} is not an ordinary work tree (a bare repository has none), so Shipment cannot \
             tell where a worktree belongs",
            main_root.display()
        ))),
    }
}

async fn local_branches(main: &Repository) -> Result<HashSet<String>> {
    let args = ["for-each-ref", "--format=%(refname)", "refs/heads"];
    let (code, out, errors) = main.answer(&args, usize::MAX, LOOKUP_TIMEOUT).await?;
    if code != 0 {
        return Err(internal(format!(
            "Git could not list the branches: {}",
            lookup_reason(&errors)
        )));
    }
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| line.strip_prefix("refs/heads/"))
        .map(str::to_lowercase)
        .collect())
}

async fn head_commit(main: &Repository) -> Result<String> {
    let args = ["rev-parse", "--verify", "HEAD^{commit}"];
    let (code, out, _) = main.answer(&args, 256, LOOKUP_TIMEOUT).await?;
    let text = String::from_utf8_lossy(&out).trim().to_string();
    if code == 0 && matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(text)
    } else {
        Err(bad_request(
            "Git could not read this project's current commit. A project needs at least one \
             commit before it can get a worktree",
        ))
    }
}

/// The keys of every folder Git has a record for, even one that was moved away.
async fn records(main: &Repository) -> Result<HashSet<String>> {
    let paths: Vec<String> = main
        .worktrees()
        .await?
        .worktrees
        .into_iter()
        .map(|worktree| worktree.path)
        .collect();
    blocking(move || paths.iter().map(|path| path_key(Path::new(path))).collect()).await
}

/// Whether the name is unusable: Git has a record for the folder, or something is at the path.
async fn folder_taken(folder: &Path, recorded: &Arc<HashSet<String>>) -> Result<bool> {
    let (folder, recorded) = (folder.to_path_buf(), Arc::clone(recorded));
    blocking(move || {
        if recorded.contains(&path_key(&folder)) {
            return Ok(true);
        }
        match fs::symlink_metadata(&folder) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await?
    .map_err(internal)
}

/// Refuses a folder where worktrees belong that is a file or a Git project of its own. A folder
/// that is not there yet is fine, and so is one that is a link to a folder.
async fn check_folders(folders: &[&Path]) -> Result<()> {
    let folders: Vec<PathBuf> = folders.iter().map(|folder| folder.to_path_buf()).collect();
    blocking(move || {
        for folder in &folders {
            match fs::metadata(folder) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(folder).is_ok() {
                        return Err(bad_request(format!(
                            "{} is a link to a folder that cannot be found, so Shipment cannot keep \
                             worktrees there",
                            folder.display()
                        )));
                    }
                    break;
                }
                Err(error) => {
                    return Err(bad_request(format!(
                        "Shipment could not look at {}: {error}",
                        folder.display()
                    )))
                }
                Ok(meta) if !meta.is_dir() => return Err(bad_request(is_a_file(folder))),
                Ok(_) => {}
            }
            if fs::symlink_metadata(folder.join(".git")).is_ok() {
                return Err(bad_request(format!(
                    "{} is a Git project, so Shipment will not put worktrees inside it",
                    folder.display()
                )));
            }
        }
        Ok(())
    })
    .await?
}

fn is_a_file(path: &Path) -> String {
    format!(
        "{} is a file, so Shipment cannot keep worktrees in it. Move or rename the file",
        path.display()
    )
}

/// Makes the three folders from the outside in, each only if it is missing. Returns which of
/// them this call made, and the path that stopped it (with the error, or `None` for a file).
/// A folder that vanishes between two steps, because another project's failed create removed
/// it, is made again a few times; then it counts as made by this call only if this call made
/// it again.
fn make_levels(levels: &[PathBuf; 3]) -> ([bool; 3], Option<(PathBuf, Option<io::Error>)>) {
    let mut made = [false; 3];
    let (mut at, mut tries) = (0, 0);
    while at < levels.len() {
        let path = &levels[at];
        let mut retry = false;
        match fs::create_dir(path) {
            Ok(()) => made[at] = true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                made[at] = false;
                match fs::metadata(path) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) if at == 2 => {}
                    Ok(_) => return (made, Some((path.clone(), None))),
                    Err(_) if tries < REMAKE_LIMIT => retry = true,
                    Err(_) if fs::symlink_metadata(path).is_ok() => {
                        let broken = io::Error::new(
                            io::ErrorKind::NotFound,
                            "it is a link to a folder that cannot be found",
                        );
                        return (made, Some((path.clone(), Some(broken))));
                    }
                    Err(error) => return (made, Some((path.clone(), Some(error)))),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && at > 0 => {
                if tries >= REMAKE_LIMIT {
                    return (made, Some((path.clone(), Some(error))));
                }
                tries += 1;
                made[at - 1] = false;
                at -= 1;
                continue;
            }
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied && tries < REMAKE_LIMIT =>
            {
                retry = true;
            }
            Err(error) => return (made, Some((path.clone(), Some(error)))),
        }
        if retry {
            tries += 1;
            std::thread::sleep(SETTLE_PAUSE);
            continue;
        }
        at += 1;
    }
    (made, None)
}

enum Removal {
    Gone,
    /// Still there, for example because it is not empty.
    Kept,
    /// A link or a file is there instead of a folder.
    Foreign,
}

/// Removes an empty, real folder (never recursively, never a link).
fn remove_empty_dir(path: &Path) -> Removal {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Removal::Gone,
        Err(_) => Removal::Kept,
        Ok(meta) if meta.is_symlink() || !meta.is_dir() => Removal::Foreign,
        Ok(_) => match fs::remove_dir(path) {
            Ok(()) => Removal::Gone,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Removal::Gone,
            Err(_) => Removal::Kept,
        },
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(internal)
}

/// The path with its longest existing part resolved, so a folder that does not exist yet
/// compares equal to the spelling Git recorded.
fn resolved(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut tail = Vec::new();
    let mut probe = absolute.as_path();
    loop {
        if let Ok(real) = fs::canonicalize(probe) {
            let mut out = files::display_path(real);
            out.extend(tail.iter().rev());
            return out;
        }
        match (probe.parent(), probe.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                probe = parent;
            }
            _ => return absolute,
        }
    }
}

/// A key that treats paths differing only in letter case as the same, because a name taken by
/// a worktree record must never be reused.
fn path_key(path: &Path) -> String {
    let path = resolved(path);
    files::lexical(&path)
        .map(|parts| parts.join("/"))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
        .to_lowercase()
}

fn branch_slug(title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !c.is_alphanumeric() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(BRANCH_SLUG_LIMIT);
    let mut slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        return BRANCH_FALLBACK.to_string();
    }
    // Windows reads these as devices, so a folder with such a name cannot be made there.
    let device = matches!(slug.as_str(), "con" | "prn" | "aux" | "nul")
        || (slug.len() == 4
            && (slug.starts_with("com") || slug.starts_with("lpt"))
            && matches!(slug.as_bytes()[3], b'1'..=b'9'));
    if device {
        slug.push_str("-task");
    }
    slug
}

#[cfg(test)]
mod tests {
    use std::{
        process::Command,
        sync::atomic::{AtomicU32, Ordering},
        time::Instant,
    };

    use super::*;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "shipment-worktree-unit-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(files::display_path(path.canonicalize().unwrap()))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn branch_listed(project: &Path, branch: &str) -> bool {
        !git(project, &["branch", "--list", branch]).is_empty()
    }

    /// A project, its commit and a claim with the branch and an empty folder made.
    fn claimed<'a>(main: &'a Repository, commit: &'a str, container: &'a Path) -> Claim<'a> {
        let folder = container.join("t");
        fs::create_dir_all(&folder).unwrap();
        git(main.root(), &["branch", "shipment/t", commit]);
        Claim {
            main,
            branch: "shipment/t".to_string(),
            commit,
            folder,
            container,
            made_outer: false,
            made_container: true,
            made_folder: true,
            abandoned: Vec::new(),
        }
    }

    fn make_link(link: &Path, target: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let made = Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J failed: {made:?}");
        }
    }

    fn project(scratch: &Scratch) -> (Repository, String) {
        let project = scratch.0.join("proj");
        fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        fs::write(project.join("hello.txt"), "hello\n").unwrap();
        git(&project, &["add", "."]);
        git(&project, &["commit", "-q", "-m", "first"]);
        let commit = git(&project, &["rev-parse", "HEAD"]);
        (Repository::at(project), commit)
    }

    #[tokio::test]
    async fn a_timeout_ends_everything_git_started() {
        let scratch = Scratch::new();
        let started = Instant::now();
        let ran = run_changing(
            &scratch.0,
            &["-c", "alias.nap=!sleep 3 && echo late > late.txt", "nap"],
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert!(matches!(ran, Ran::TimedOut { stopped: true }));
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!scratch.0.join("late.txt").exists());
    }

    #[tokio::test]
    async fn undo_removes_only_an_empty_folder_and_an_unmoved_branch() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let claim = claimed(&main, &commit, &container);
        fs::write(claim.folder.join("stranger.txt"), "not ours\n").unwrap();

        let left = claim.undo().await;

        assert_eq!(left, vec![claim.folder_item()]);
        assert!(claim.folder.join("stranger.txt").is_file());
        assert!(!branch_listed(main.root(), "shipment/t"));

        git(main.root(), &["branch", "shipment/t", &commit]);
        fs::remove_file(claim.folder.join("stranger.txt")).unwrap();
        git(
            main.root(),
            &["commit", "-q", "--allow-empty", "-m", "more"],
        );
        git(main.root(), &["branch", "-f", "shipment/t", "HEAD"]);
        let left = claim.undo().await;
        assert_eq!(
            left,
            vec![claim.branch_item()],
            "a moved branch was deleted"
        );
        assert!(!container.exists());
        assert!(branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn undo_leaves_a_folder_this_request_did_not_make() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let mut claim = claimed(&main, &commit, &container);
        claim.made_folder = false;

        let left = claim.undo().await;

        assert_eq!(left, Vec::<String>::new());
        assert!(
            claim.folder.is_dir(),
            "an empty folder somebody else made was removed"
        );
        assert!(!branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn undo_leaves_everything_a_worktree_record_is_on() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let claim = claimed(&main, &commit, &container);
        git(
            main.root(),
            &[
                "worktree",
                "add",
                &claim.folder.to_string_lossy(),
                "shipment/t",
            ],
        );
        fs::remove_dir_all(&claim.folder).unwrap();
        fs::create_dir(&claim.folder).unwrap();

        let left = claim.undo().await;

        assert_eq!(left.len(), 3, "{left:?}");
        assert!(claim.folder.is_dir());
        assert!(branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn undo_leaves_a_link_that_took_the_place_of_the_folder_and_names_it() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let claim = claimed(&main, &commit, &container);
        let target = scratch.0.join("somebody-elses-folder");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("marker.txt"), "theirs\n").unwrap();
        fs::remove_dir(&claim.folder).unwrap();
        make_link(&claim.folder, &target);

        let left = claim.undo().await;

        assert_eq!(left, vec![claim.folder_item()], "the link must be named");
        assert!(
            claim.folder.join("marker.txt").is_file(),
            "the link that took the place of the folder was removed"
        );
        assert!(target.join("marker.txt").is_file());
        assert!(!branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn undo_leaves_a_link_that_took_the_place_of_the_container_and_names_it() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let elsewhere = scratch.0.join("somebody-elses-folder");
        fs::create_dir(&elsewhere).unwrap();
        fs::create_dir_all(container.parent().unwrap()).unwrap();
        make_link(&container, &elsewhere);
        let claim = claimed(&main, &commit, &container);

        let left = claim.undo().await;

        let shown = container.display().to_string();
        assert!(
            left.iter().any(|item| item.contains(&shown)),
            "the link is left in place but not named: {left:?}"
        );
        assert!(
            container.is_dir() && elsewhere.is_dir(),
            "the link that took the place of the container was removed"
        );
        assert!(!branch_listed(main.root(), "shipment/t"));
    }

    // --- Round 4b -----------------------------------------------------------------------------

    fn levels_of(scratch: &Scratch) -> [PathBuf; 3] {
        let outer = scratch.0.join("shipment-worktrees");
        let project = outer.join("proj");
        let folder = project.join("task");
        [outer, project, folder]
    }

    #[test]
    fn made_flags_say_what_this_call_made() {
        let scratch = Scratch::new();
        let levels = levels_of(&scratch);
        let (made, failure) = make_levels(&levels);
        assert!(failure.is_none());
        assert_eq!(made, [true, true, true]);

        let scratch = Scratch::new();
        let levels = levels_of(&scratch);
        fs::create_dir_all(&levels[1]).unwrap();
        let (made, failure) = make_levels(&levels);
        assert!(failure.is_none());
        assert_eq!(made, [false, false, true]);
    }

    /// Another project's failed create makes and removes the shared outer folder while this call
    /// makes its three folders. The other thread removes the outer folder at most twice per round
    /// (less than the limit of tries the code keeps for a folder that vanished) and never once the
    /// project folder is in it, because a folder that is not empty cannot be removed. A bounded
    /// retry therefore always gets through, and every round must end with all three folders, no
    /// error, and flags that claim the two folders only this call can make.
    #[test]
    fn b1_make_levels_survives_another_thread_that_makes_and_removes_the_outer_folder() {
        use std::sync::{
            atomic::{AtomicBool, AtomicU64},
            Arc,
        };

        let scratch = Scratch::new();
        let levels = levels_of(&scratch);
        let go = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicU64::new(0));
        let quit = Arc::new(AtomicBool::new(false));
        let other = {
            let (outer, go, done, quit) = (
                levels[0].clone(),
                Arc::clone(&go),
                Arc::clone(&done),
                Arc::clone(&quit),
            );
            std::thread::spawn(move || {
                let wait = |nanos: u64| {
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_nanos(nanos) {
                        std::hint::spin_loop();
                    }
                };
                let mut seen = 0;
                while !quit.load(Ordering::Acquire) {
                    let round = go.load(Ordering::Acquire);
                    if round == seen {
                        std::hint::spin_loop();
                        continue;
                    }
                    seen = round;
                    wait(round * 997 % 150_000);
                    for cycle in 0..2 {
                        let _ = fs::create_dir(&outer);
                        wait((round + cycle) * 131 % 20_000);
                        let _ = fs::remove_dir(&outer);
                        wait(round * 53 % 10_000);
                    }
                    done.store(round, Ordering::Release);
                }
            })
        };

        let started = Instant::now();
        let (mut rounds, mut failures) = (0u64, Vec::new());
        while rounds < 20_000 && started.elapsed() < Duration::from_secs(8) {
            rounds += 1;
            go.store(rounds, Ordering::Release);
            let (made, failure) = make_levels(&levels);
            while done.load(Ordering::Acquire) != rounds {
                std::hint::spin_loop();
            }
            match failure {
                Some((path, error)) => failures.push(format!(
                    "round {rounds}: {} stopped it: {}",
                    path.display(),
                    error.map_or("it is a file".to_string(), |error| error.to_string())
                )),
                None => {
                    if !levels.iter().all(|level| level.is_dir()) {
                        failures.push(format!("round {rounds}: a folder is missing: {made:?}"));
                    } else if !(made[1] && made[2]) {
                        failures.push(format!(
                            "round {rounds}: the flags do not claim the folders only this call can \
                             make: {made:?}"
                        ));
                    }
                }
            }
            let _ = fs::remove_dir(&levels[2]);
            let _ = fs::remove_dir(&levels[1]);
            let _ = fs::remove_dir(&levels[0]);
        }
        quit.store(true, Ordering::Release);
        other.join().unwrap();

        assert!(
            failures.is_empty(),
            "{} of {rounds} rounds failed, the first ones: {:#?}",
            failures.len(),
            &failures[..failures.len().min(5)]
        );
        eprintln!("b1: {rounds} rounds in {:?}", started.elapsed());
    }

    #[test]
    fn b4_hook_note_for_a_hook_that_may_still_run_says_the_lock_may_go_only_when_git_has_ended() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("shipment-worktrees").join("proj");
        let claim = claimed(&main, &commit, &container);
        let lock = claim.folder.join("index.lock");

        let note = claim.hook_note(
            &format!("took too long{}", stop_note(false)),
            Some(lock.clone()),
        );

        let lower = note.to_lowercase();
        assert!(note.contains(&lock.display().to_string()), "{note}");
        assert!(
            lower.contains("only once git has ended") || lower.contains("only after git has ended"),
            "the note does not say that the file may be removed only once Git has ended: {note}"
        );
    }
}
