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
/// For every Git call that changes something: the branch, the registration, the fill, the hook.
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
    let commit = head_commit(&main).await?;
    let taken = local_branches(&main).await?;
    // A user branch called shipment stops Git from making any branch named shipment/....
    let prefix = if taken.contains("shipment") {
        "shipment-tasks/"
    } else {
        "shipment/"
    };
    let recorded = Arc::new(records(&main).await?);

    let base = branch_slug(title);
    for n in 1..=SUFFIX_LIMIT {
        let tail = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let branch = format!("{prefix}{tail}");
        let folder = container.join(&tail);
        if taken.contains(&branch.to_lowercase()) || folder_taken(&folder, &recorded).await? {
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
        };
        match claim.make_folders().await {
            Ok(true) => return claim.finish().await,
            Ok(false) => {
                claim.undo(false).await;
            }
            Err(error) => {
                let left = claim.undo(false).await;
                return Err(bad_request(compose(&error.to_string(), &left)));
            }
        }
    }
    Err(bad_request(
        "Could not find a free branch name for this task",
    ))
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
}

impl Claim<'_> {
    fn branch_item(&self) -> String {
        format!("the branch {}", self.branch)
    }

    fn folder_item(&self) -> String {
        format!("the folder {}", self.folder.display())
    }

    /// An error that names everything this request left in place.
    fn refusal(&self, reason: &str) -> AgentError {
        bad_request(compose(
            reason,
            &[self.folder_item(), RECORD.to_string(), self.branch_item()],
        ))
    }

    /// Makes the container if missing and then the worktree folder, each failing if it exists.
    /// `Ok(false)` means someone else already has the folder.
    async fn make_folders(&mut self) -> Result<bool> {
        let (container, folder) = (self.container.to_path_buf(), self.folder.clone());
        let made = blocking(move || {
            let made_container = match fs::create_dir(&container) {
                Ok(()) => true,
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists && container.is_dir() =>
                {
                    false
                }
                Err(error) => return Err((container, error)),
            };
            match fs::create_dir(&folder) {
                Ok(()) => Ok((made_container, true)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    Ok((made_container, false))
                }
                Err(error) => {
                    if made_container {
                        let _ = fs::remove_dir(&container);
                    }
                    Err((folder, error))
                }
            }
        })
        .await?;
        match made {
            Ok((made_container, made_folder)) => {
                self.made_container = made_container;
                self.made_folder = made_folder;
                Ok(made_folder)
            }
            Err((path, error)) => Err(bad_request(format!(
                "Shipment could not make the folder {}: {}",
                path.display(),
                if error.kind() == io::ErrorKind::PermissionDenied {
                    "permission denied. Check that you may write there".to_string()
                } else {
                    error.to_string()
                }
            ))),
        }
    }

    /// Undoes the claim, but only while that removes nothing except an empty folder this
    /// request made and the branch it made (deleted only if it still points at its commit).
    /// With `registered` set, a record at the folder's path means the folder is not ours alone.
    /// Returns what is left in place.
    async fn undo(&self, registered: bool) -> Vec<String> {
        let all = vec![self.folder_item(), RECORD.to_string(), self.branch_item()];
        if registered
            && !matches!(records(self.main).await, Ok(r) if !r.contains(&path_key(&self.folder)))
        {
            return all;
        }
        let (folder, container, made_container) = (
            self.folder.clone(),
            self.container.to_path_buf(),
            self.made_container,
        );
        let emptied = blocking(move || {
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
        if !matches!(emptied, Ok(true)) {
            return vec![self.folder_item(), self.branch_item()];
        }
        let reference = format!("refs/heads/{}", self.branch);
        let args = ["update-ref", "-d", &reference, self.commit];
        match run_changing(self.main.root(), &args, limit(GIT_LIMIT, GIT_LIMIT_VAR)).await {
            Ok(Ran::Done) => Vec::new(),
            _ => vec![self.branch_item()],
        }
    }

    /// Registers the folder without checking anything out, confirms the record is ours, fills the
    /// folder without overwriting anything, then runs the project's hook.
    async fn finish(self) -> Result<Made> {
        let wait = limit(GIT_LIMIT, GIT_LIMIT_VAR);
        let folder_arg = self.folder.to_string_lossy().into_owned();
        let register = [
            "worktree",
            "add",
            "--no-checkout",
            &folder_arg,
            &self.branch,
        ];
        match run_changing(self.main.root(), &register, wait).await? {
            Ran::Done => {}
            Ran::Failed(reason) => {
                let left = self.undo(true).await;
                return Err(bad_request(compose(
                    &format!("Git could not make the worktree: {reason}"),
                    &left,
                )));
            }
            Ran::TimedOut => {
                return Err(bad_request(compose(
                    "Git took too long to make the worktree and was stopped",
                    &[
                        self.folder_item(),
                        "any worktree record Git made".to_string(),
                        self.branch_item(),
                    ],
                )));
            }
        }
        let key = path_key(&self.folder);
        let ours = matches!(self.main.worktrees().await, Ok(list) if list.worktrees.iter().any(
            |w| path_key(Path::new(&w.path)) == key && w.branch.as_deref() == Some(&self.branch)));
        if !ours {
            return Err(self.refusal(
                "Git has no record of this folder on this task's branch, so Shipment did not use it",
            ));
        }
        match run_changing(&self.folder, &["read-tree", "-m", "-u", "HEAD"], wait).await? {
            Ran::Done => {}
            Ran::Failed(reason) => {
                return Err(self.refusal(&format!("Git could not fill the folder: {reason}")))
            }
            Ran::TimedOut => {
                return Err(self.refusal("Git took too long to fill the folder and was stopped"))
            }
        }
        let warning = self.run_hook(wait).await;
        Ok(Made {
            path: files::normalize(&self.folder),
            branch: self.branch,
            warning,
        })
    }

    /// Runs the project's post-checkout hook as a plain `git worktree add` would. A hook that
    /// fails never fails the create; the result carries a warning instead.
    async fn run_hook(&self, wait: Duration) -> Option<String> {
        let zeros = "0".repeat(self.commit.len());
        let args = [
            "hook",
            "run",
            "--ignore-missing",
            "post-checkout",
            "--",
            &zeros,
            self.commit,
            "1",
        ];
        let problem = match run_changing(&self.folder, &args, wait).await {
            Ok(Ran::Done) => return None,
            Ok(Ran::TimedOut) => "took too long and was stopped".to_string(),
            Ok(Ran::Failed(reason)) if reason.contains("not a git command") => {
                let hook = self
                    .main
                    .answer(
                        &["rev-parse", "--git-path", "hooks/post-checkout"],
                        4096,
                        LOOKUP_TIMEOUT,
                    )
                    .await
                    .ok()
                    .map(|(_, out, _)| self.main.root().join(String::from_utf8_lossy(&out).trim()));
                if !hook.is_some_and(|hook| hook.is_file()) {
                    return None;
                }
                "was not run because this Git is older than 2.36".to_string()
            }
            Ok(Ran::Failed(reason)) => format!("failed ({reason})"),
            Err(error) => format!("could not be run ({error})"),
        };
        Some(format!(
            "The project's post-checkout hook {problem}. The worktree is ready"
        ))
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
        Ran::TimedOut => Err(bad_request(format!(
            "Git took too long to make the branch {branch} and was stopped. Nothing was removed; \
             if the branch exists it was left in place"
        ))),
    }
}

enum Ran {
    Done,
    /// Git ended with an error; the text is its first error line.
    Failed(String),
    /// Git ran out of time and was stopped. Nothing is cleaned up after this.
    TimedOut,
}

/// Runs a git command that changes something, with a time limit. On a timeout the whole process
/// tree is ended (waiting for that is itself limited).
async fn run_changing(cwd: &Path, args: &[&str], limit: Duration) -> Result<Ran> {
    let mut spec = SpawnSpec::new(git_program()?);
    spec.cwd = Some(cwd.to_path_buf());
    spec.args = [
        "-c",
        "core.fsmonitor=false",
        "--no-optional-locks",
        "--literal-pathspecs",
    ]
    .iter()
    .chain(args)
    .map(Into::into)
    .collect();
    for (name, value) in [
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ] {
        spec.env.insert(name.into(), value.into());
    }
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
            let _ = tokio::time::timeout(STOP_LIMIT, process.kill()).await;
            Ok(Ran::TimedOut)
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
    fn claimed<'a>(
        scratch: &Scratch,
        main: &'a Repository,
        commit: &'a str,
        container: &'a Path,
    ) -> Claim<'a> {
        let folder = container.join("t");
        fs::create_dir_all(&folder).unwrap();
        git(main.root(), &["branch", "shipment/t", commit]);
        let _ = scratch;
        Claim {
            main,
            branch: "shipment/t".to_string(),
            commit,
            folder,
            container,
            made_container: true,
            made_folder: true,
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
        assert!(matches!(ran, Ran::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!scratch.0.join("late.txt").exists());
    }

    #[tokio::test]
    async fn a_failed_git_call_reports_its_own_error_line() {
        let scratch = Scratch::new();
        let ran = run_changing(&scratch.0, &["rev-parse", "--verify", "nothing"], GIT_LIMIT)
            .await
            .unwrap();
        assert!(matches!(ran, Ran::Failed(reason) if reason.starts_with("fatal:")));
    }

    #[tokio::test]
    async fn undo_removes_only_an_empty_folder_and_an_unmoved_branch() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("proj-worktrees");
        let claim = claimed(&scratch, &main, &commit, &container);
        fs::write(claim.folder.join("stranger.txt"), "not ours\n").unwrap();

        let left = claim.undo(false).await;

        assert_eq!(left, vec![claim.folder_item(), claim.branch_item()]);
        assert!(claim.folder.join("stranger.txt").is_file());
        assert!(branch_listed(main.root(), "shipment/t"));

        fs::remove_file(claim.folder.join("stranger.txt")).unwrap();
        git(
            main.root(),
            &["commit", "-q", "--allow-empty", "-m", "more"],
        );
        git(main.root(), &["branch", "-f", "shipment/t", "HEAD"]);
        let left = claim.undo(false).await;
        assert_eq!(
            left,
            vec![claim.branch_item()],
            "a moved branch was deleted"
        );
        assert!(!container.exists());
        assert!(branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn undo_leaves_everything_when_a_record_points_at_the_folder() {
        let scratch = Scratch::new();
        let (main, commit) = project(&scratch);
        let container = scratch.0.join("proj-worktrees");
        let claim = claimed(&scratch, &main, &commit, &container);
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

        let left = claim.undo(true).await;

        assert_eq!(left.len(), 3, "{left:?}");
        assert!(claim.folder.is_dir());
        assert!(branch_listed(main.root(), "shipment/t"));
    }

    #[tokio::test]
    async fn the_project_lock_admits_one_holder_and_gives_up_waiting() {
        let scratch = Scratch::new();
        let first = lock_project(&scratch.0, Duration::from_secs(1))
            .await
            .unwrap();
        let waited = Instant::now();
        let error = lock_project(&scratch.0, Duration::from_millis(200)).await;
        assert!(error.is_err());
        assert!(waited.elapsed() < Duration::from_secs(2));
        drop(first);
        assert!(lock_project(&scratch.0, Duration::from_secs(1))
            .await
            .is_ok());
    }

    #[test]
    fn device_names_get_a_usable_branch_name() {
        assert_eq!(branch_slug("NUL"), "nul-task");
        assert_eq!(branch_slug("Com1"), "com1-task");
        assert_eq!(branch_slug("Fix cart total"), "fix-cart-total");
        assert_eq!(branch_slug("!!!"), BRANCH_FALLBACK);
    }
}
