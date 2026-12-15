//! Creating a task worktree. The rule behind every step: cleanup removes only what this request
//! provably made, and "Git did not answer" is an error, never "no".

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use verre_agent_api::{
    process::{Process, SpawnSpec},
    Result, WireLog,
};

use crate::{bad_request, files, internal, workspace::Repository};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const TREE_LIST_TIMEOUT: Duration = Duration::from_secs(60);
const ADD_TIMEOUT: Duration = Duration::from_secs(120);
const CHANGE_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_LIMIT: Duration = Duration::from_secs(10);
const SUFFIX_LIMIT: u32 = 1000;
const BRANCH_PREFIX: &str = "shipment/";
const BRANCH_FALLBACK: &str = "shipment/task";
const BRANCH_SLUG_LIMIT: usize = 50;

type Locks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;

/// Held while a request changes a project's branches, worktrees or worktree folders.
#[must_use]
pub(crate) struct ProjectGuard {
    _guard: OwnedMutexGuard<()>,
}

/// One async lock per project, keyed by its canonical shared Git folder. Every request that
/// changes a project's worktrees takes it, so two of them never choose the same name.
pub(crate) async fn lock_project(shared_git_dir: &Path) -> ProjectGuard {
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let key = path_key(shared_git_dir);
    let lock = {
        let mut locks = LOCKS.get_or_init(Locks::default).lock().unwrap();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(key).or_default())
    };
    ProjectGuard {
        _guard: lock.lock_owned().await,
    }
}

/// Creates a new worktree and branch beside the project that contains `cwd`. Leaves nothing
/// behind that it made when git refuses, and touches nothing it did not make.
pub(crate) async fn create(cwd: &Path, title: &str) -> Result<(PathBuf, String)> {
    let not_a_project =
        || bad_request("This folder is not a Git project, so it cannot get a worktree");
    let Some(found) = Repository::discover(cwd).await? else {
        return Err(not_a_project());
    };
    let listed = found.worktrees().await?;
    let main_root = PathBuf::from(listed.main_root.ok_or_else(not_a_project)?);
    let main = Repository::at(main_root.clone());
    let shared = shared_git_dir(&main, &main_root).await?;
    let (Some(parent), Some(name)) = (main_root.parent(), main_root.file_name()) else {
        return Err(bad_request(
            "This project folder has no parent folder for worktrees",
        ));
    };
    let container = parent.join(format!("{}-worktrees", name.to_string_lossy()));

    let _held = lock_project(&shared).await;

    let mut base = branch_base(title);
    if !branch_name_valid(&main, &base).await? {
        base = BRANCH_FALLBACK.to_string();
    }
    let commit = head_commit(&main).await?;
    let records = main.worktrees().await?;
    let recorded = Arc::new(
        blocking({
            let paths: Vec<String> = records.worktrees.into_iter().map(|w| w.path).collect();
            move || {
                paths
                    .iter()
                    .map(|path| path_key(Path::new(path)))
                    .collect::<HashSet<_>>()
            }
        })
        .await?,
    );

    for n in 1..=SUFFIX_LIMIT {
        let branch = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let tail = branch.strip_prefix(BRANCH_PREFIX).unwrap_or(&branch);
        let folder = container.join(tail);
        if folder_taken(&folder, &recorded).await? || branch_exists(&main, &branch).await? {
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
        match claim_folder(&mut claim).await {
            Ok(true) => return fill(claim).await,
            Ok(false) => {
                claim.release().await;
            }
            Err(error) => {
                claim.release().await;
                return Err(error);
            }
        }
    }
    Err(bad_request(
        "Could not find a free branch name for this task",
    ))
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
    fn branch_ref(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    /// Deletes the branch only while it still points at the commit this request made it at.
    async fn delete_branch(&self, left: &mut Vec<String>) {
        let reference = self.branch_ref();
        let deleted = matches!(
            run_changing(
                self.main.root(),
                &["update-ref", "-d", &reference, self.commit],
                CHANGE_TIMEOUT
            )
            .await,
            Ok(Ran::Exited(status)) if status.success()
        );
        if !deleted {
            left.push(format!("the branch {}", self.branch));
        }
    }

    async fn remove_empty_container(&self) {
        if self.made_container {
            let container = self.container.to_path_buf();
            let _ = blocking(move || fs::remove_dir(container)).await;
        }
    }

    /// Undoes a claim before `git worktree add` ran: the folder is still the empty one made here.
    async fn release(&self) -> Vec<String> {
        let mut left = Vec::new();
        if self.made_folder {
            let folder = self.folder.clone();
            if !matches!(blocking(move || fs::remove_dir(folder)).await, Ok(Ok(()))) {
                left.push(format!("the folder {}", self.folder.display()));
            }
        }
        if left.is_empty() {
            self.remove_empty_container().await;
            self.delete_branch(&mut left).await;
        }
        left
    }

    /// Undoes a failed or timed out `git worktree add`. Files are removed only when they are in
    /// the commit this request checked out; anything else in the folder is somebody else's.
    async fn cleanup(&self) -> Vec<String> {
        let mut left = Vec::new();
        let folder_key = path_key(&self.folder);
        let recorded = match self.main.worktrees().await {
            Ok(list) => Some(
                list.worktrees
                    .iter()
                    .any(|worktree| path_key(Path::new(&worktree.path)) == folder_key),
            ),
            Err(_) => None,
        };
        let listing = self
            .main
            .answer(
                &["ls-tree", "-r", "-z", "--name-only", self.commit],
                usize::MAX,
                TREE_LIST_TIMEOUT,
            )
            .await;
        let folder_note = format!("the folder {}", self.folder.display());
        let cleared = match listing {
            Ok((0, names)) => {
                let folder = self.folder.clone();
                let keep_dot_git = recorded != Some(false);
                match blocking(move || remove_checked_out(&folder, &names, keep_dot_git)).await {
                    Ok(Ok(strangers)) => Some(!strangers),
                    _ => Some(false),
                }
            }
            _ => None,
        };
        match (cleared, recorded) {
            (Some(true), Some(true)) => {
                let folder = self.folder.to_string_lossy().into_owned();
                let removed = matches!(
                    run_changing(
                        self.main.root(),
                        &["worktree", "remove", "--force", "--force", &folder],
                        CHANGE_TIMEOUT
                    )
                    .await,
                    Ok(Ran::Exited(status)) if status.success()
                );
                if !removed {
                    left.push(format!("the worktree record for {}", self.folder.display()));
                }
            }
            (Some(true), Some(false)) => {
                let folder = self.folder.clone();
                match blocking(move || fs::remove_dir(folder)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {}
                    _ => left.push(folder_note),
                }
            }
            _ => {
                left.push(folder_note);
                if recorded != Some(false) {
                    left.push("its worktree record".to_string());
                }
            }
        }
        if left.is_empty() {
            self.remove_empty_container().await;
            self.delete_branch(&mut left).await;
        } else {
            left.push(format!("the branch {}", self.branch));
        }
        left
    }
}

fn compose(why: &str, left: &[String]) -> String {
    if left.is_empty() {
        why.to_string()
    } else {
        format!(
            "{why}. Shipment left these in place because it could not prove they were its own, \
             or could not remove them: {}",
            left.join(", ")
        )
    }
}

async fn fill(claim: Claim<'_>) -> Result<(PathBuf, String)> {
    let folder_arg = claim.folder.to_string_lossy().into_owned();
    let ran = run_changing(
        claim.main.root(),
        &["worktree", "add", &folder_arg, &claim.branch],
        ADD_TIMEOUT,
    )
    .await;
    let why = match ran {
        Ok(Ran::Exited(status)) if status.success() => {
            return Ok((files::normalize(&claim.folder), claim.branch.clone()));
        }
        Ok(Ran::Exited(_)) => "Git could not create the worktree",
        Ok(Ran::TimedOut) => "Git took too long to create the worktree and was stopped",
        Ok(Ran::Stuck) => {
            return Err(bad_request(compose(
                "Git did not stop when asked, so nothing was cleaned up",
                &[
                    format!("the folder {}", claim.folder.display()),
                    format!("the branch {}", claim.branch),
                ],
            )));
        }
        Err(error) => {
            claim.cleanup().await;
            return Err(error);
        }
    };
    let left = claim.cleanup().await;
    Err(bad_request(compose(why, &left)))
}

async fn claim_branch(main: &Repository, branch: &str, commit: &str) -> Result<bool> {
    match run_changing(main.root(), &["branch", branch, commit], CHANGE_TIMEOUT).await? {
        Ran::Exited(status) if status.success() => Ok(true),
        Ran::Exited(_) => {
            if branch_exists(main, branch).await? {
                Ok(false)
            } else {
                Err(bad_request("Git could not create the branch for this task"))
            }
        }
        Ran::TimedOut | Ran::Stuck => Err(bad_request(format!(
            "Git did not finish creating the branch {branch} and was stopped. A branch with \
             that name may exist; it was left alone because it cannot be proved to be Shipment's"
        ))),
    }
}

/// Creates the container if missing and then the worktree folder, each failing if it exists.
/// `Ok(false)` means someone else already has the folder.
async fn claim_folder(claim: &mut Claim<'_>) -> Result<bool> {
    let container = claim.container.to_path_buf();
    let folder = claim.folder.clone();
    let (made_container, made_folder) = blocking(move || -> io::Result<(bool, bool)> {
        let made_container = match fs::create_dir(&container) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !container.is_dir() {
                    return Err(io::Error::other(format!(
                        "{} is not a folder",
                        container.display()
                    )));
                }
                false
            }
            Err(error) => return Err(error),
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
                Err(error)
            }
        }
    })
    .await?
    .map_err(internal)?;
    claim.made_container = made_container;
    claim.made_folder = made_folder;
    Ok(made_folder)
}

/// Removes what a checkout of `commit` puts in `folder` (`names` is its `ls-tree -r -z`
/// listing), one entry at a time without following links, and empty folders it leaves.
/// Anything else is somebody else's and stays. The `.git` file is kept while a worktree record
/// still points at it, because Git needs it to forget the record. Returns whether anything
/// else is left.
fn remove_checked_out(folder: &Path, names: &[u8], keep_dot_git: bool) -> io::Result<bool> {
    let mut paths = HashSet::new();
    let mut dirs = HashSet::new();
    for name in names.split(|byte| *byte == 0).filter(|n| !n.is_empty()) {
        let name = String::from_utf8_lossy(name).into_owned();
        let mut end = 0;
        while let Some(slash) = name[end..].find('/') {
            end += slash;
            dirs.insert(name[..end].to_string());
            end += 1;
        }
        paths.insert(name);
    }
    match walk(folder, "", &paths, &dirs, keep_dot_git) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        other => other,
    }
}

fn walk(
    dir: &Path,
    rel: &str,
    paths: &HashSet<String>,
    dirs: &HashSet<String>,
    keep_dot_git: bool,
) -> io::Result<bool> {
    let mut strangers = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(&path)?;
        if rel.is_empty() && name == ".git" {
            if meta.is_file() {
                if !keep_dot_git {
                    remove_file(&path)?;
                }
            } else {
                strangers = true;
            }
        } else if files::is_link_or_reparse(&path)? {
            if paths.contains(&child) {
                remove_file(&path).or_else(|_| fs::remove_dir(&path))?;
            } else {
                strangers = true;
            }
        } else if meta.is_dir() {
            if dirs.contains(&child) || paths.contains(&child) {
                if walk(&path, &child, paths, dirs, keep_dot_git)? || fs::remove_dir(&path).is_err()
                {
                    strangers = true;
                }
            } else {
                strangers = true;
            }
        } else if meta.is_file() && paths.contains(&child) {
            remove_file(&path)?;
        } else {
            strangers = true;
        }
    }
    Ok(strangers)
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let mut permissions = fs::symlink_metadata(path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
            fs::remove_file(path)
        }
        other => other,
    }
}

enum Ran {
    Exited(ExitStatus),
    /// Git ran too long. It and everything it started has ended.
    TimedOut,
    /// Git ran too long and something it started would not end, so its files may still be in use.
    Stuck,
}

/// Runs a git command that changes something. On a timeout the whole process tree is ended and
/// confirmed gone before this returns, so cleanup never races a git still writing.
async fn run_changing(root: &Path, args: &[&str], limit: Duration) -> Result<Ran> {
    let mut spec = SpawnSpec::new("git");
    spec.cwd = Some(root.to_path_buf());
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
    let (process, output) = match Process::spawn(spec, Arc::new(WireLog::new(16 * 1024))) {
        Ok(started) => started,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(internal("Git is not installed or could not be started"));
        }
        Err(error) => return Err(internal(error)),
    };
    drop(output);
    process.close_stdin();
    match tokio::time::timeout(limit, process.wait()).await {
        Ok(Ok(status)) => Ok(Ran::Exited(status)),
        Ok(Err(error)) => Err(internal(error)),
        Err(_) => Ok(match process.kill_and_confirm(STOP_LIMIT).await {
            Ok(()) => Ran::TimedOut,
            Err(_) => Ran::Stuck,
        }),
    }
}

/// Checks that the project's main folder is a real work tree whose Git folder is `.git` inside
/// it, and returns the canonical shared Git folder.
async fn shared_git_dir(main: &Repository, main_root: &Path) -> Result<PathBuf> {
    let dot_git = main_root.join(".git");
    let meta = blocking({
        let dot_git = dot_git.clone();
        move || fs::symlink_metadata(dot_git)
    })
    .await?;
    match meta {
        Ok(meta) if meta.is_dir() => {}
        Ok(meta) if meta.is_file() => {
            let (code, out) = main
                .answer(
                    &["rev-parse", "--show-superproject-working-tree"],
                    4096,
                    LOOKUP_TIMEOUT,
                )
                .await?;
            return Err(bad_request(if code == 0 && !out.trim_ascii().is_empty() {
                "This project is a submodule of another project, so Shipment will not create a \
                 worktree for it"
            } else {
                "This project keeps its Git folder somewhere else, so Shipment will not create a \
                 worktree for it"
            }));
        }
        Ok(_) => return Err(unclear_git_folder()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(bad_request(
                "This project's main folder is a bare Git repository, not a work tree, so \
                 Shipment cannot tell where a worktree belongs",
            ));
        }
        Err(error) => return Err(internal(error)),
    }
    let (code, out) = main
        .answer(&["rev-parse", "--git-common-dir"], 4096, LOOKUP_TIMEOUT)
        .await?;
    if code != 0 {
        return Err(unclear_git_folder());
    }
    let reported = main_root.join(String::from_utf8_lossy(&out).trim());
    let (reported, expected) =
        blocking(move || (fs::canonicalize(reported), fs::canonicalize(dot_git))).await?;
    match (reported, expected) {
        (Ok(reported), Ok(expected)) if reported == expected => Ok(files::display_path(expected)),
        _ => Err(unclear_git_folder()),
    }
}

fn unclear_git_folder() -> verre_agent_api::AgentError {
    bad_request(
        "Shipment cannot tell where this project's Git folder is, so it will not create a \
         worktree for it",
    )
}

async fn yes_no(repo: &Repository, args: &[&str]) -> Result<bool> {
    match repo.answer(args, 4096, LOOKUP_TIMEOUT).await?.0 {
        0 => Ok(true),
        1 => Ok(false),
        code => Err(internal(format!("Git gave an unexpected answer ({code})"))),
    }
}

async fn branch_exists(main: &Repository, branch: &str) -> Result<bool> {
    yes_no(
        main,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .await
}

async fn branch_name_valid(main: &Repository, branch: &str) -> Result<bool> {
    yes_no(main, &["check-ref-format", &format!("refs/heads/{branch}")]).await
}

async fn head_commit(main: &Repository) -> Result<String> {
    let (code, out) = main
        .answer(
            &["rev-parse", "--verify", "HEAD^{commit}"],
            256,
            LOOKUP_TIMEOUT,
        )
        .await?;
    let text = String::from_utf8_lossy(&out).trim().to_string();
    let hex = matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit());
    if code == 0 && hex {
        Ok(text)
    } else {
        Err(bad_request(
            "Git could not read this project's current commit. A project needs at least one \
             commit before it can get a worktree",
        ))
    }
}

/// Whether the name is unusable: Git has a record for the folder (even if the folder was moved
/// away), or something is already at the path.
async fn folder_taken(folder: &Path, recorded: &Arc<HashSet<String>>) -> Result<bool> {
    let folder = folder.to_path_buf();
    let recorded = Arc::clone(recorded);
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

fn branch_base(title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !c.is_alphanumeric() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(BRANCH_SLUG_LIMIT);
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        BRANCH_FALLBACK.to_string()
    } else {
        format!("{BRANCH_PREFIX}{slug}")
    }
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
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo(scratch: &Scratch) -> (PathBuf, String) {
        let project = scratch.0.join("proj");
        fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        fs::write(project.join("hello.txt"), "hello\n").unwrap();
        git(&project, &["add", "."]);
        git(&project, &["commit", "-q", "-m", "first"]);
        let commit = git(&project, &["rev-parse", "HEAD"]);
        (project, commit)
    }

    fn branch_listed(project: &Path, branch: &str) -> bool {
        !git(project, &["branch", "--list", branch]).is_empty()
    }

    fn records(project: &Path) -> usize {
        git(project, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count()
    }

    /// A claim whose branch, folder and `git worktree add` are done, as `fill` leaves it on failure.
    fn filled<'a>(
        main: &'a Repository,
        project: &Path,
        container: &'a Path,
        commit: &'a str,
    ) -> Claim<'a> {
        let folder = container.join("t");
        fs::create_dir_all(&folder).unwrap();
        git(project, &["branch", "shipment/t", commit]);
        git(
            project,
            &["worktree", "add", &folder.to_string_lossy(), "shipment/t"],
        );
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
        assert!(
            !scratch.0.join("late.txt").exists(),
            "something git started kept running after the timeout"
        );
    }

    #[tokio::test]
    async fn cleanup_keeps_what_the_request_did_not_make_and_then_finishes() {
        let scratch = Scratch::new();
        let (project, commit) = repo(&scratch);
        let main = Repository::at(project.clone());
        let container = scratch.0.join("proj-worktrees");
        fs::create_dir_all(&container).unwrap();
        let claim = filled(&main, &project, &container, &commit);
        fs::write(claim.folder.join("stranger.txt"), "not ours\n").unwrap();

        let left = claim.cleanup().await;

        assert!(!left.is_empty(), "nothing was reported as left in place");
        assert!(claim.folder.join("stranger.txt").is_file());
        assert!(branch_listed(&project, "shipment/t"));
        assert_eq!(records(&project), 2);
        assert!(!claim.folder.join("hello.txt").exists());

        fs::remove_file(claim.folder.join("stranger.txt")).unwrap();
        let left = claim.cleanup().await;

        assert!(left.is_empty(), "{left:?}");
        assert!(!claim.folder.exists());
        assert!(!container.exists());
        assert!(!branch_listed(&project, "shipment/t"));
        assert_eq!(records(&project), 1);
    }

    #[tokio::test]
    async fn cleanup_forgets_a_locked_half_made_record() {
        let scratch = Scratch::new();
        let (project, commit) = repo(&scratch);
        let main = Repository::at(project.clone());
        let container = scratch.0.join("proj-worktrees");
        fs::create_dir_all(&container).unwrap();
        let claim = filled(&main, &project, &container, &commit);
        git(
            &project,
            &[
                "worktree",
                "lock",
                "--reason",
                "initializing",
                &claim.folder.to_string_lossy(),
            ],
        );

        let left = claim.cleanup().await;

        assert!(left.is_empty(), "{left:?}");
        assert_eq!(records(&project), 1);
        assert!(!claim.folder.exists());
        assert!(!branch_listed(&project, "shipment/t"));
    }

    #[tokio::test]
    async fn a_branch_that_moved_is_not_deleted() {
        let scratch = Scratch::new();
        let (project, commit) = repo(&scratch);
        let main = Repository::at(project.clone());
        let container = scratch.0.join("proj-worktrees");
        git(&project, &["branch", "shipment/t", &commit]);
        fs::write(project.join("more.txt"), "more\n").unwrap();
        git(&project, &["add", "."]);
        git(&project, &["commit", "-q", "-m", "second"]);
        git(&project, &["branch", "-f", "shipment/t", "HEAD"]);
        let claim = Claim {
            main: &main,
            branch: "shipment/t".to_string(),
            commit: &commit,
            folder: container.join("t"),
            container: &container,
            made_container: false,
            made_folder: false,
        };

        let left = claim.release().await;

        assert_eq!(left, vec!["the branch shipment/t".to_string()]);
        assert!(branch_listed(&project, "shipment/t"));
    }

    #[tokio::test]
    async fn the_project_lock_admits_one_holder_at_a_time() {
        let scratch = Scratch::new();
        let first = lock_project(&scratch.0).await;
        let waiting = tokio::spawn({
            let path = scratch.0.clone();
            async move {
                let _second = lock_project(&path).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "a second holder got in");
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the waiter never got the lock")
            .unwrap();
    }

    #[test]
    fn removal_only_touches_files_of_the_checked_out_commit() {
        let scratch = Scratch::new();
        let folder = scratch.0.join("f");
        fs::create_dir_all(folder.join("src")).unwrap();
        fs::write(folder.join("a.txt"), "a").unwrap();
        fs::write(folder.join("src").join("b.txt"), "b").unwrap();
        fs::write(folder.join("src").join("mine.txt"), "stranger").unwrap();
        fs::write(folder.join(".git"), "gitdir: x").unwrap();

        let strangers = remove_checked_out(&folder, b"a.txt\0src/b.txt\0", true).unwrap();

        assert!(strangers);
        assert!(!folder.join("a.txt").exists());
        assert!(!folder.join("src").join("b.txt").exists());
        assert!(folder.join("src").join("mine.txt").is_file());
        assert!(folder.join(".git").is_file());
    }
}
