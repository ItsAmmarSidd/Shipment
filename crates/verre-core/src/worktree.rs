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
/// For every Git call that changes something: the branch, the worktree add (fill and hook).
const GIT_LIMIT: Duration = Duration::from_secs(300);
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
    /// Set when the worktree is ready but the project's own post-checkout hook did not run well.
    pub warning: Option<String>,
}

/// Creates a new worktree and branch beside the project that contains `cwd`.
pub(crate) async fn create(cwd: &Path, title: &str) -> Result<Made> {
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
    let container = parent.join(format!("{}-worktrees", name.to_string_lossy()));

    let _held = lock_project(&shared, limit(LOCK_WAIT, LOCK_WAIT_VAR)).await?;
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
        if branch_blocked(&taken, &branch.to_lowercase())
            || folder_taken(&folder, &recorded).await?
        {
            continue;
        }
        if !claim_branch(&main, &branch, &commit).await? {
            continue;
        }
        let mut claim = Claim {
            main: &main,
            branch,
            commit: &commit,
            folder,
            container: &container,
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
                    "Git will not open {} because the folder belongs to another user. {}",
                    cwd.display(),
                    why(&errors)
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
    container: &'a Path,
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

    /// Makes the container if missing and then the worktree folder. `Ok(false)` means someone
    /// else already has the folder; it is theirs and is never touched.
    async fn make_folders(&mut self) -> Result<bool> {
        fn make(path: &Path) -> io::Result<bool> {
            match fs::create_dir(path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error),
            }
        }
        let (container, folder) = (self.container.to_path_buf(), self.folder.clone());
        let made = blocking(move || {
            let container_made = make(&container).map_err(|error| (container.clone(), error))?;
            match make(&folder) {
                Ok(folder_made) => Ok((container_made, folder_made)),
                Err(error) => {
                    if container_made {
                        let _ = fs::remove_dir(&container);
                    }
                    Err((folder, error))
                }
            }
        })
        .await?;
        let (path, error) = match made {
            Ok((made_container, made_folder)) => {
                self.made_container = made_container;
                self.made_folder = made_folder;
                return Ok(made_folder);
            }
            Err(failed) => failed,
        };
        let why = if error.kind() == io::ErrorKind::PermissionDenied {
            "permission denied. Check that you may write there".to_string()
        } else {
            error.to_string()
        };
        Err(bad_request(format!(
            "Shipment could not make the folder {}: {why}",
            path.display()
        )))
    }

    /// Undoes the claim. It removes the folder only if this request made it, it is empty and no
    /// worktree record is on it, and the branch only if it still points at its commit and no
    /// worktree record is on it. Returns what is left in place.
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
        } else if self.made_folder {
            let (folder, container, made_container) = (
                self.folder.clone(),
                self.container.to_path_buf(),
                self.made_container,
            );
            let gone = blocking(move || {
                let gone = match fs::remove_dir(&folder) {
                    Ok(()) => true,
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                };
                if gone && made_container {
                    let _ = fs::remove_dir(&container);
                }
                gone
            })
            .await;
            if !matches!(gone, Ok(true)) {
                left.push(self.folder_item());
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
        let ran = match run_changing(self.main.root(), &args, limit(GIT_LIMIT, GIT_LIMIT_VAR)).await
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
        let problem = match (ran, ours) {
            (Ran::Done, true) => None,
            (Ran::Done, false) => {
                return Err(self.refusal(
                    "Git said the worktree was made, but its record for this folder is not on \
                     this task's branch, so Shipment did not use it",
                ))
            }
            (Ran::Failed(reason), false) => {
                let mut left = self.undo().await;
                left.extend(self.abandoned.iter().cloned());
                let reason = format!("Git could not make the worktree: {reason}");
                return Err(bad_request(compose(&reason, &left)));
            }
            (Ran::TimedOut { stopped }, false) => {
                let reason = format!(
                    "Git took too long to make the worktree{}",
                    stop_note(stopped)
                );
                return Err(self.refusal(&reason));
            }
            (Ran::Failed(reason), true) => Some(format!("failed ({reason})")),
            (Ran::TimedOut { stopped }, true) => {
                Some(format!("took too long{}", stop_note(stopped)))
            }
        };
        // Git writes the new worktree's index once the folder is filled, just before the hook.
        if problem.is_some() {
            match self.has_index().await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(self.refusal(
                        "Git recorded the worktree but stopped before it filled the folder",
                    ))
                }
                Err(_) => return Err(self.unanswered("where the worktree's index is")),
            }
        }
        let mut notes = Vec::new();
        if let Some(problem) = problem {
            notes.push(format!(
                "The project's post-checkout hook {problem}. The worktree is ready"
            ));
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

    fn unanswered(&self, what: &str) -> AgentError {
        self.refusal(&format!(
            "Git did not answer when Shipment asked it {what}, so Shipment cannot tell what the \
             worktree command did"
        ))
    }

    /// Whether the new worktree's own index file exists. Git writes it once the folder is
    /// filled, before the post-checkout hook runs. Git is asked where it is, because it renames
    /// its record folder when the name is taken.
    async fn has_index(&self) -> Result<bool> {
        let folder = Repository::at(self.folder.clone());
        let (code, out, _) = folder
            .answer(&["rev-parse", "--git-path", "index"], 4096, LOOKUP_TIMEOUT)
            .await?;
        let text = String::from_utf8_lossy(&out).trim().to_string();
        if code != 0 || text.is_empty() {
            return Err(internal("Git could not say where the index is"));
        }
        let index = self.folder.join(text);
        blocking(move || index.is_file()).await
    }
}

/// How a timed out Git ended, said only as far as it is known.
fn stop_note(stopped: bool) -> &'static str {
    if stopped {
        " and was stopped"
    } else {
        ", and Shipment could not confirm that it ended"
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
        Ran::Failed(reason) => {
            if local_branches(main).await?.contains(&branch.to_lowercase()) {
                Ok(false)
            } else {
                Err(bad_request(format!(
                    "Git could not make the branch {branch}: {reason}"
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
    /// Git ended with an error; the text is its first error line.
    Failed(String),
    /// Git ran out of time. `stopped` is set only when ending it was confirmed.
    TimedOut {
        stopped: bool,
    },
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
        Ok(Ok(_)) => Ok(Ran::Failed(why(&process.exit_detail().await))),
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

/// Git's own first error line from `text`, or its first line, or the exit status.
fn why(text: &str) -> String {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let status = lines
        .next()
        .unwrap_or("")
        .trim_matches(['(', ')'])
        .to_string();
    let rest: Vec<&str> = lines.collect();
    let errors = |line: &&&str| line.starts_with("fatal:") || line.starts_with("error:");
    rest.iter()
        .find(errors)
        .or_else(|| rest.iter().find(|line| !line.starts_with("hint:")))
        .map_or(status, |line| (*line).to_string())
}

/// Checks that this is an ordinary work tree and returns the canonical shared Git folder. A
/// submodule, a project with its Git folder elsewhere and a bare repository are refused.
async fn check_work_tree(found: &Repository, main_root: &Path) -> Result<PathBuf> {
    let work = found.root().to_path_buf();
    let dot_git = work.join(".git");
    let (is_dir, text) = blocking({
        let dot_git = dot_git.clone();
        move || {
            (
                fs::symlink_metadata(&dot_git).map(|meta| meta.is_dir()),
                fs::read_to_string(&dot_git),
            )
        }
    })
    .await?;
    if !is_dir.map_err(internal)? {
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
            return Err(bad_request(format!(
                "The Git folder of {} is kept elsewhere ({git_folder}), so Shipment will not make \
                 a worktree for it",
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
            why(&errors)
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
}
