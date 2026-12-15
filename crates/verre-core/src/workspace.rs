use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::io::{AsyncRead, AsyncReadExt};
use verre_agent_api::Result;
use verre_proto::rpc::{
    FilePreviewContent, GitDiffResult, GitFileChange, GitStatusResult, OpenExternalParams,
    OpenTarget, WorkspaceFileResult, WorktreeInfo, WorktreeRemovalCheck, WorktreeRemoveResult,
    WorktreesResult,
};

use crate::{bad_request, files, internal};

#[cfg(target_os = "linux")]
mod system_open;
#[cfg(not(target_os = "linux"))]
use open::that_detached as open_in_system;
#[cfg(target_os = "linux")]
use system_open::open_in_system;

const TEXT_LIMIT: usize = 256 * 1024;
const IMAGE_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const PDF_LIMIT: usize = 16 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Repository {
    root: PathBuf,
    config: Vec<String>,
}

impl Repository {
    pub(crate) async fn discover(cwd: &Path) -> Result<Option<Self>> {
        if !cwd.is_dir() {
            return Ok(None);
        }
        let repo = Self {
            root: cwd.to_owned(),
            config: Vec::new(),
        };
        let Some(output) = repo
            .run(&["rev-parse", "--show-toplevel"], usize::MAX)
            .await?
        else {
            return Ok(None);
        };
        let root = files::directory(Path::new(output.line()))?;
        if !files::normalize(cwd).starts_with(&root) {
            return Err(bad_request("Git work tree does not contain the workspace"));
        }
        Ok(Some(Self {
            root,
            config: Vec::new(),
        }))
    }

    pub(crate) async fn discover_worktrees(cwd: &Path) -> Result<Option<Self>> {
        let repo = Self::discover(cwd).await?;
        if repo.is_some() || !cwd.is_dir() {
            return Ok(repo);
        }
        let mut bare = Self {
            root: cwd.to_owned(),
            config: Vec::new(),
        };
        let Some(output) = bare
            .run(
                &["rev-parse", "--is-bare-repository", "--absolute-git-dir"],
                usize::MAX,
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(root) = output.line().strip_prefix("true\n") else {
            return Ok(None);
        };
        bare.root = files::directory(Path::new(root))?;
        if !files::normalize(cwd).starts_with(&bare.root) {
            return Err(bad_request("Git directory does not contain the workspace"));
        }
        Ok(Some(bare))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    async fn run(&self, args: &[&str], limit: usize) -> Result<Option<Capture>> {
        Ok(self
            .run_status(args, limit, GIT_TIMEOUT)
            .await?
            .and_then(|(success, data)| success.then_some(data)))
    }

    /// Like `run`, but says whether git succeeded instead of folding failure into `None`.
    async fn run_status(
        &self,
        args: &[&str],
        limit: usize,
        timeout: Duration,
    ) -> Result<Option<(bool, Capture)>> {
        let mut cmd = tokio::process::Command::new("git");
        cmd.current_dir(&self.root)
            .args([
                "-c",
                "core.fsmonitor=false",
                "--no-optional-locks",
                "--literal-pathspecs",
            ])
            .args(&self.config)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        #[cfg(target_os = "linux")]
        verre_agent_api::process::remove_appimage_environment(cmd.as_std_mut());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(internal(error)),
        };
        let stdout = child.stdout.take().expect("piped git stdout");
        let (status, data) = tokio::time::timeout(timeout, async {
            tokio::try_join!(child.wait(), capture_async(stdout, limit))
        })
        .await
        .map_err(|_| internal("Git command timed out"))?
        .map_err(internal)?;
        Ok(Some((status.success(), data)))
    }

    async fn disable_filters(&mut self) -> Result<()> {
        let Some(keys) = self
            .run(
                &[
                    "config",
                    "--null",
                    "--name-only",
                    "--get-regexp",
                    r"^filter\..*\.(clean|process|required)$",
                ],
                usize::MAX,
            )
            .await?
        else {
            return Ok(());
        };
        for key in keys
            .data
            .split(|byte| *byte == 0)
            .filter(|key| !key.is_empty())
        {
            let key = std::str::from_utf8(key).map_err(internal)?;
            let value = if key.ends_with(".required") {
                "false"
            } else {
                ""
            };
            self.config.extend(["-c".into(), format!("{key}={value}")]);
        }
        Ok(())
    }

    async fn head(&self) -> Result<Option<Capture>> {
        self.run(&["rev-parse", "--verify", "HEAD"], 128).await
    }

    async fn empty_tree(&self) -> Result<Capture> {
        self.run(&["hash-object", "-t", "tree", "--stdin"], 128)
            .await?
            .ok_or_else(|| internal("Could not resolve Git's empty tree"))
    }

    pub(crate) async fn status(mut self) -> Result<GitStatusResult> {
        self.disable_filters().await?;
        let branch = match self.run(&["symbolic-ref", "--short", "HEAD"], 1024).await? {
            Some(branch) => Some(branch),
            None => self.run(&["rev-parse", "--short", "HEAD"], 128).await?,
        }
        .map(|branch| branch.line().to_owned());
        let status = self
            .run(
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "-uall",
                    "--ignore-submodules=dirty",
                ],
                usize::MAX,
            )
            .await?
            .ok_or_else(|| internal("Could not read Git status"))?;
        let mut files = status_files(&status.data);
        if !files.is_empty() {
            let base = match self.head().await? {
                Some(head) => head,
                None => self.empty_tree().await?,
            };
            let stats = self
                .run(
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--ignore-submodules=dirty",
                        "--numstat",
                        "-z",
                        "--find-renames",
                        base.line(),
                        "--",
                    ],
                    usize::MAX,
                )
                .await?
                .ok_or_else(|| internal("Could not read Git change counts"))?;
            apply_stats(&mut files, &stats.data);
        }
        Ok(GitStatusResult {
            is_repo: true,
            root: Some(self.root.to_string_lossy().into_owned()),
            branch,
            dirty: !files.is_empty(),
            files,
        })
    }

    pub(crate) async fn diff(mut self, rel_path: &str) -> Result<GitDiffResult> {
        let path = relative_path(rel_path)?;
        let full_path = contained_path(&self.root, &path)?;
        if full_path
            .strip_prefix(&self.root)
            .is_ok_and(has_git_component)
        {
            return Err(bad_request("Git metadata is outside the work tree files"));
        }
        let path = path
            .iter()
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        self.disable_filters().await?;
        let head = self.head().await?;
        let old = match &head {
            Some(head) => {
                self.run(
                    &["show", "--no-textconv", &format!("{}:{path}", head.line())],
                    TEXT_LIMIT,
                )
                .await?
            }
            None => None,
        };
        let new = tokio::task::spawn_blocking(move || read_diff_file(&full_path))
            .await
            .map_err(internal)??;
        let mut result = GitDiffResult {
            path: path.clone(),
            ..Default::default()
        };
        result.binary = old.iter().chain(&new).any(|data| data.binary);
        result.truncated = old.iter().chain(&new).any(|data| data.truncated);
        if result.binary {
            return Ok(result);
        }
        let base = match head {
            Some(head) => head,
            None => self.empty_tree().await?,
        };
        let diff = self
            .run(
                &[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--ignore-submodules=dirty",
                    base.line(),
                    "--",
                    &path,
                ],
                TEXT_LIMIT,
            )
            .await?
            .ok_or_else(|| internal("Could not read Git diff"))?;
        result.old_text = old.map(|data| data.text(&mut result.truncated));
        result.new_text = new.map(|data| data.text(&mut result.truncated));
        result.diff = (!diff.data.is_empty()).then(|| diff.text(&mut result.truncated));
        Ok(result)
    }

    pub(crate) async fn worktrees(&self) -> Result<WorktreesResult> {
        let output = self
            .run(&["worktree", "list", "--porcelain", "-z"], usize::MAX)
            .await?
            .ok_or_else(|| internal("Could not list Git worktrees"))?;
        Ok(parse_worktrees(&output.data, &self.root))
    }
}

const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(120);
const WORKTREE_SUFFIX_LIMIT: u32 = 1000;
const BRANCH_PREFIX: &str = "shipment/";
const BRANCH_FALLBACK: &str = "shipment/task";
const BRANCH_SLUG_LIMIT: usize = 50;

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

impl Repository {
    async fn succeeds(&self, args: &[&str]) -> bool {
        matches!(
            self.run_status(args, usize::MAX, GIT_TIMEOUT).await,
            Ok(Some((true, _)))
        )
    }

    async fn branch_exists(&self, branch: &str) -> bool {
        self.succeeds(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .await
    }
}

/// Creates a new worktree and branch beside the project that contains `cwd`. Leaves nothing
/// behind when git refuses.
pub(crate) async fn create_worktree(cwd: &Path, title: &str) -> Result<(PathBuf, String)> {
    let not_a_project =
        || bad_request("This folder is not a Git project, so it cannot get a worktree");
    let Some(found) = Repository::discover(cwd).await? else {
        return Err(not_a_project());
    };
    let listed = found.worktrees().await?;
    let main_root = PathBuf::from(listed.main_root.ok_or_else(not_a_project)?);
    let main = Repository {
        root: main_root.clone(),
        config: Vec::new(),
    };
    let (Some(parent), Some(name)) = (main_root.parent(), main_root.file_name()) else {
        return Err(bad_request(
            "This project folder has no parent folder for worktrees",
        ));
    };
    let container = parent.join(format!("{}-worktrees", name.to_string_lossy()));
    let created_container = !container.exists();

    let mut base = branch_base(title);
    if !main
        .succeeds(&["check-ref-format", "--branch", &base])
        .await
    {
        base = BRANCH_FALLBACK.to_string();
    }
    let mut chosen = None;
    for n in 1..=WORKTREE_SUFFIX_LIMIT {
        let branch = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let tail = branch.strip_prefix(BRANCH_PREFIX).unwrap_or(&branch);
        let folder = container.join(tail);
        if !folder.exists() && !main.branch_exists(&branch).await {
            chosen = Some((branch, folder));
            break;
        }
    }
    let (branch, folder) =
        chosen.ok_or_else(|| bad_request("Could not find a free branch name for this task"))?;

    let folder_arg = folder.to_string_lossy().into_owned();
    let added = main
        .run_status(
            &["worktree", "add", "-b", &branch, &folder_arg, "HEAD"],
            usize::MAX,
            WORKTREE_ADD_TIMEOUT,
        )
        .await;
    if matches!(added, Ok(Some((true, _)))) {
        return Ok((files::normalize(&folder), branch));
    }
    if folder.exists() {
        let _ = fs::remove_dir_all(&folder);
    }
    // Only this folder's record: `worktree prune` would also forget worktrees on a missing drive.
    main.succeeds(&["worktree", "remove", "--force", &folder_arg])
        .await;
    if main.branch_exists(&branch).await {
        main.succeeds(&["branch", "-D", &branch]).await;
    }
    if created_container {
        let _ = fs::remove_dir(&container);
    }
    match added {
        Err(error) => Err(error),
        _ => Err(bad_request("Git could not create the worktree")),
    }
}

const WORKTREE_STATUS_TIMEOUT: Duration = Duration::from_secs(60);
const WORKTREE_FORGET_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether `child` is `folder` or lies inside it. `folder` must already be canonical. When the
/// two cannot be compared reliably the answer is "inside", so callers refuse.
pub(crate) fn is_inside(child: &Path, folder: &Path) -> bool {
    if let Ok(resolved) = fs::canonicalize(child) {
        return resolved.starts_with(folder);
    }
    match (files::lexical(child), files::lexical(folder)) {
        (Some(child), Some(folder)) => child.starts_with(&folder),
        _ => true,
    }
}

/// A symbolic link, or on Windows any reparse point such as a junction.
fn is_link(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Everything the removal check learned about a folder. `blocked` is the first rule that
/// refuses it; the other fields are only filled in once the folder is a registered worktree.
struct Inspection {
    canon: PathBuf,
    main_root: Option<PathBuf>,
    blocked: Option<String>,
    changed: u32,
    branch: Option<String>,
    merged: bool,
}

impl Inspection {
    fn refused(canon: PathBuf, reason: &str) -> Self {
        Self {
            canon,
            main_root: None,
            blocked: Some(reason.to_string()),
            changed: 0,
            branch: None,
            merged: false,
        }
    }

    fn verdict(&self) -> WorktreeRemovalCheck {
        WorktreeRemovalCheck {
            blocked_reason: self.blocked.clone(),
            changed_files: self.changed,
            branch: self.branch.clone(),
            branch_merged: self.merged,
        }
    }
}

const NOT_A_WORKTREE: &str =
    "This folder is not a worktree that Git knows about, so it cannot be deleted from here.";

/// Paths of worktrees that Git has locked, from `git worktree list --porcelain -z`.
fn locked_worktrees(data: &[u8]) -> Vec<PathBuf> {
    let mut locked = Vec::new();
    let mut current: Option<PathBuf> = None;
    for field in data.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            current = Some(PathBuf::from(String::from_utf8_lossy(path).as_ref()));
        } else if field == b"locked" || field.starts_with(b"locked ") {
            locked.extend(current.clone());
        }
    }
    locked
}

/// Number of changed paths in `git status --porcelain=v1 -z` output. A rename or copy is one
/// change although git prints two paths for it.
fn count_changes(data: &[u8]) -> u32 {
    let mut records = data.split(|byte| *byte == 0);
    let mut count = 0;
    while let Some(record) = records.next().filter(|record| record.len() > 3) {
        if record[..2].contains(&b'R') || record[..2].contains(&b'C') {
            records.next();
        }
        count += 1;
    }
    count
}

async fn inspect(
    path: &Path,
    user_home: &Path,
    data_root: &Path,
    live: &(dyn Fn(&Path) -> bool + Sync),
) -> Result<Inspection> {
    let plain = path.to_path_buf();
    if !path.is_absolute() || is_link(path) {
        return Ok(Inspection::refused(plain, NOT_A_WORKTREE));
    }
    let Ok(canon) = fs::canonicalize(path) else {
        return Ok(Inspection::refused(plain, NOT_A_WORKTREE));
    };
    if !canon.is_dir() {
        return Ok(Inspection::refused(canon, NOT_A_WORKTREE));
    }
    if canon.parent().is_none() {
        return Ok(Inspection::refused(
            canon,
            "This is a whole drive or the top of the file system, so it can never be deleted from here.",
        ));
    }
    for protected in [user_home, data_root] {
        let holds_it = match fs::canonicalize(protected) {
            Ok(resolved) => resolved.starts_with(&canon),
            Err(_) => match (files::lexical(protected), files::lexical(&canon)) {
                (Some(protected), Some(folder)) => protected.starts_with(&folder),
                _ => false,
            },
        };
        if holds_it {
            return Ok(Inspection::refused(
                canon,
                "This is your home folder, or it holds your home folder or Shipment's own data, so it can never be deleted from here.",
            ));
        }
    }

    let here = files::display_path(canon.clone());
    let Some(repo) = Repository::discover(&here).await? else {
        return Ok(Inspection::refused(canon, NOT_A_WORKTREE));
    };
    let listed = repo.worktrees().await?;
    let Some(main_root) = listed.main_root.as_deref().map(PathBuf::from) else {
        return Ok(Inspection::refused(canon, NOT_A_WORKTREE));
    };
    if fs::canonicalize(&main_root).is_ok_and(|main| main == canon) {
        return Ok(Inspection::refused(
            canon,
            "This is the project's main folder, not a task worktree, so it can never be deleted from here.",
        ));
    }
    let matches = |info: &WorktreeInfo| {
        !info.is_main && fs::canonicalize(&info.path).is_ok_and(|listed| listed == canon)
    };
    let Some(entry) = listed.worktrees.iter().find(|info| matches(info)) else {
        return Ok(Inspection::refused(canon, NOT_A_WORKTREE));
    };
    let mut inspection = Inspection {
        canon: canon.clone(),
        main_root: Some(main_root.clone()),
        blocked: None,
        changed: 0,
        branch: entry.branch.clone(),
        merged: false,
    };
    let main = Repository {
        root: main_root,
        config: Vec::new(),
    };

    let mut worktree = Repository {
        root: here,
        config: Vec::new(),
    };
    worktree.disable_filters().await?;
    let (ok, status) = worktree
        .run_status(
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            usize::MAX,
            WORKTREE_STATUS_TIMEOUT,
        )
        .await?
        .ok_or_else(|| internal("Git is not available"))?;
    if !ok {
        return Err(bad_request(
            "Git could not tell what changed in this worktree, so nothing was deleted.",
        ));
    }
    inspection.changed = count_changes(&status.data);

    if let Some(branch) = &entry.branch {
        inspection.merged = main
            .succeeds(&[
                "merge-base",
                "--is-ancestor",
                &format!("refs/heads/{branch}"),
                "HEAD",
            ])
            .await;
    }

    let nested = listed
        .worktrees
        .iter()
        .any(|info| !matches(info) && is_inside(Path::new(&info.path), &canon));
    let locked = match main
        .run(&["worktree", "list", "--porcelain", "-z"], usize::MAX)
        .await?
    {
        Some(output) => locked_worktrees(&output.data)
            .iter()
            .any(|path| fs::canonicalize(path).is_ok_and(|locked| locked == canon)),
        None => true,
    };
    let has_submodules = match worktree
        .run(&["rev-parse", "--absolute-git-dir"], usize::MAX)
        .await?
    {
        Some(dir) => Path::new(dir.line()).join("modules").exists(),
        None => true,
    };

    inspection.blocked = if nested {
        Some("This folder holds another worktree, so deleting it would delete that one too. Delete the inner worktree first.".to_string())
    } else if locked {
        Some("Git has locked this worktree, so it cannot be deleted from here.".to_string())
    } else if has_submodules {
        Some("This worktree has its own copies of submodules, which Shipment cannot delete without risking their work.".to_string())
    } else if live(&canon) {
        Some("An agent is still running in this worktree. Stop or close it first, then delete the worktree.".to_string())
    } else if entry.branch.is_none() {
        let reachable = match entry.head.as_deref() {
            Some(head) => main
                .run(
                    &[
                        "for-each-ref",
                        "--contains",
                        head,
                        "--format=%(refname)",
                        "refs/heads",
                    ],
                    usize::MAX,
                )
                .await?
                .is_some_and(|found| !found.data.is_empty()),
            None => false,
        };
        (!reachable).then(|| {
            "This worktree is not on a branch and its latest commit is not on any branch, so deleting it could lose that work.".to_string()
        })
    } else {
        None
    };
    Ok(inspection)
}

pub(crate) async fn check_worktree_removal(
    path: &Path,
    user_home: &Path,
    data_root: &Path,
    live: &(dyn Fn(&Path) -> bool + Sync),
) -> Result<WorktreeRemovalCheck> {
    Ok(inspect(path, user_home, data_root, live).await?.verdict())
}

fn clear_readonly(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if is_link(path) {
        return;
    }
    if meta.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly(&entry.path());
            }
        }
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

fn count_left(path: &Path) -> u32 {
    if is_link(path) {
        return 1;
    }
    let mut count = 1;
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                count += count_left(&entry.path());
            }
        }
    }
    count
}

pub(crate) async fn remove_worktree(
    path: &Path,
    confirmed_changed_files: u32,
    user_home: &Path,
    data_root: &Path,
    live: &(dyn Fn(&Path) -> bool + Sync),
) -> Result<WorktreeRemoveResult> {
    let first = inspect(path, user_home, data_root, live).await?;
    if let Some(reason) = first.blocked {
        return Err(bad_request(reason));
    }
    if first.changed != confirmed_changed_files {
        return Err(bad_request(format!(
            "This worktree now has {} changed files, but you confirmed {}. Nothing was deleted; look at the list again and confirm.",
            first.changed, confirmed_changed_files
        )));
    }
    // The check runs again right before the delete, so the folder must still be the same
    // registered worktree with the same changes and nothing running in it.
    let second = inspect(path, user_home, data_root, live).await?;
    if second.blocked.is_some()
        || second.canon != first.canon
        || second.changed != first.changed
        || second.branch != first.branch
    {
        return Err(bad_request(
            "This worktree changed while it was being checked, so nothing was deleted. Try again.",
        ));
    }
    let (Some(main_root), target) = (second.main_root.clone(), second.canon.clone()) else {
        return Err(bad_request(NOT_A_WORKTREE));
    };
    let main = Repository {
        root: main_root,
        config: Vec::new(),
    };
    let branch = second.branch.clone();

    clear_readonly(&target);
    if let Err(error) = fs::remove_dir_all(&target) {
        let left = count_left(&target);
        return Err(internal(format!(
            "Could not delete the whole folder ({error}). About {left} items are still in {}. The branch was kept. Close anything that is using those files and try again.",
            files::display_path(target).display()
        )));
    }

    // The folder is gone, so this drops only its own record. `worktree prune` would also forget
    // other worktrees whose folder is missing for now, for example on an unplugged drive.
    let record = files::display_path(target.clone())
        .to_string_lossy()
        .into_owned();
    let forgotten = matches!(
        main.run_status(
            &["worktree", "remove", "--force", &record],
            usize::MAX,
            WORKTREE_FORGET_TIMEOUT
        )
        .await,
        Ok(Some((true, _)))
    );
    let mut result = WorktreeRemoveResult {
        branch: branch.clone(),
        branch_deleted: false,
        branch_kept_reason: None,
    };
    let Some(branch) = branch else {
        return Ok(result);
    };
    if !forgotten {
        result.branch_kept_reason = Some(format!(
            "The folder is gone, but Git could not tidy its records, so the branch {branch} was kept."
        ));
    } else if !second.merged {
        result.branch_kept_reason = Some(format!(
            "The branch {branch} has work that is not in the main folder's branch yet, so it was kept. Merge it, or delete it yourself when you no longer need it."
        ));
    } else if main.succeeds(&["branch", "-d", &branch]).await {
        result.branch_deleted = true;
    } else {
        result.branch_kept_reason = Some(format!(
            "Git would not delete the branch {branch}, so it was kept."
        ));
    }
    Ok(result)
}

pub async fn git_status(cwd: &Path) -> Result<GitStatusResult> {
    match Repository::discover(cwd).await? {
        Some(repo) => repo.status().await,
        None => Ok(GitStatusResult::default()),
    }
}

pub async fn git_diff(cwd: &Path, rel_path: &str) -> Result<GitDiffResult> {
    relative_path(rel_path)?;
    Repository::discover(cwd)
        .await?
        .ok_or_else(|| bad_request("Workspace is not inside a Git work tree"))?
        .diff(rel_path)
        .await
}

fn parse_worktrees(data: &[u8], root: &Path) -> WorktreesResult {
    let mut result = WorktreesResult {
        is_repo: true,
        ..Default::default()
    };
    let mut fields = data.split(|byte| *byte == 0);
    while let Some(path) = fields.find_map(|field| field.strip_prefix(b"worktree ")) {
        let path = files::normalize(Path::new(String::from_utf8_lossy(path).as_ref()));
        let is_main = result.main_root.is_none();
        let mut worktree = WorktreeInfo {
            path: path.to_string_lossy().into_owned(),
            is_main,
            is_current: path == root,
            branch: None,
            head: None,
            detached: false,
        };
        if is_main {
            result.main_root = Some(worktree.path.clone());
        }
        let mut bare = false;
        for field in fields.by_ref().take_while(|field| !field.is_empty()) {
            if let Some(head) = field.strip_prefix(b"HEAD ") {
                worktree.head = Some(String::from_utf8_lossy(head).into_owned());
            } else if let Some(branch) = field.strip_prefix(b"branch refs/heads/") {
                worktree.branch = Some(String::from_utf8_lossy(branch).into_owned());
            } else if field == b"detached" {
                worktree.detached = true;
            } else if field == b"bare" {
                bare = true;
            }
        }
        if !bare {
            result.worktrees.push(worktree);
        }
    }
    result
}

pub(crate) fn read_file(
    cwd: Option<&Path>,
    raw: &str,
    workspace_only: bool,
) -> Result<WorkspaceFileResult> {
    let relative = if workspace_only {
        Some(relative_path(raw)?)
    } else {
        None
    };
    let path = match &relative {
        Some(path) => path.clone(),
        None => expand_tilde(raw)?,
    };
    if !valid_preview_path(&path) {
        return Err(bad_request("Invalid file preview path"));
    }
    let target = match cwd {
        Some(cwd) => {
            let joined = cwd.join(path);
            if workspace_only {
                files::reject_links_under(cwd, &joined)?
            } else {
                joined
            }
        }
        None if !workspace_only && path.is_absolute() => path,
        None => return Err(bad_request("File preview requires a workspace directory")),
    };
    let canonical = fs::canonicalize(&target)
        .map(files::display_path)
        .map_err(|_| bad_request("File does not exist or cannot be opened"))?;
    check_preview_target(&canonical, cwd)?;
    if canonical.is_dir() {
        let (path, resolved_path) = match (cwd, relative) {
            (Some(cwd), Some(relative)) => (
                preview_relative(&relative),
                preview_relative(canonical.strip_prefix(cwd).map_err(internal)?),
            ),
            _ => (raw.into(), canonical.to_string_lossy().into_owned()),
        };
        return Ok(WorkspaceFileResult {
            path,
            resolved_path,
            size_bytes: 0,
            content: FilePreviewContent::Directory {},
        });
    }
    if !canonical.is_file() {
        return Err(bad_request("Expected a regular file"));
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(&canonical).map_err(internal)?;
    let metadata = file.metadata().map_err(internal)?;
    if !metadata.is_file() {
        return Err(bad_request("Expected a regular file"));
    }
    let resolved = files::display_path(opened_file_path(&file).map_err(internal)?);
    check_preview_target(&resolved, cwd)?;

    let extension = target
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let image = match extension.as_str() {
        "png" => Some(("image/png", b"\x89PNG\r\n\x1a\n".as_slice())),
        "jpg" | "jpeg" => Some(("image/jpeg", b"\xff\xd8\xff".as_slice())),
        "webp" => Some(("image/webp", b"RIFF".as_slice())),
        "gif" => Some(("image/gif", b"GIF".as_slice())),
        _ => None,
    };
    let is_pdf = extension == "pdf";
    let limit = if is_pdf {
        5
    } else if image.is_some() {
        IMAGE_LIMIT
    } else {
        TEXT_LIMIT
    };
    let mut data = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(internal)?;
    let size_bytes = metadata.len().max(data.len() as u64);
    let content = if is_pdf {
        if size_bytes > PDF_LIMIT as u64 {
            unsupported("PDF exceeds 16 MB preview limit")
        } else if data.starts_with(b"%PDF-") {
            FilePreviewContent::Pdf {}
        } else {
            unsupported("Binary file cannot be previewed")
        }
    } else if let Some((mime_type, magic)) = image {
        if size_bytes > IMAGE_LIMIT as u64 {
            unsupported("Image exceeds 4 MB preview limit")
        } else if data.starts_with(magic)
            && match extension.as_str() {
                "webp" => data.get(8..12) == Some(b"WEBP"),
                "gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
                _ => true,
            }
        {
            FilePreviewContent::Image {
                mime_type: mime_type.into(),
                base64: STANDARD.encode(data),
            }
        } else {
            unsupported("Binary file cannot be previewed")
        }
    } else {
        text_preview(&data, &extension)
    };
    let (path, resolved_path) = match (cwd, relative) {
        (Some(cwd), Some(relative)) => (
            preview_relative(&relative),
            preview_relative(resolved.strip_prefix(cwd).map_err(internal)?),
        ),
        _ => (raw.into(), resolved.to_string_lossy().into_owned()),
    };
    Ok(WorkspaceFileResult {
        path,
        resolved_path,
        size_bytes,
        content,
    })
}

pub(crate) fn open_pdf(
    cwd: Option<&Path>,
    raw: &str,
    remote: bool,
) -> Result<(fs::File, u64, String)> {
    let relative = if remote {
        Some(relative_path(raw)?)
    } else {
        None
    };
    let path = match &relative {
        Some(path) => path.clone(),
        None => expand_tilde(raw)?,
    };
    if !valid_preview_path(&path) {
        return Err(bad_request("Invalid file preview path"));
    }
    let target = match cwd {
        Some(cwd) => {
            let joined = cwd.join(path);
            if remote {
                files::reject_links_under(cwd, &joined)?
            } else {
                joined
            }
        }
        None if !remote && path.is_absolute() => path,
        None => return Err(bad_request("File preview requires a workspace directory")),
    };
    let extension = target
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if extension != "pdf" {
        return Err(bad_request("Only PDF files can be streamed here"));
    }
    let canonical = fs::canonicalize(&target)
        .map(files::display_path)
        .map_err(|_| bad_request("File does not exist or cannot be opened"))?;
    check_preview_target(&canonical, cwd)?;
    if !canonical.is_file() {
        return Err(bad_request("Expected a regular file"));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let mut file = options.open(&canonical).map_err(internal)?;
    let metadata = file.metadata().map_err(internal)?;
    if !metadata.is_file() {
        return Err(bad_request("Expected a regular file"));
    }
    let resolved = files::display_path(opened_file_path(&file).map_err(internal)?);
    check_preview_target(&resolved, cwd)?;
    let size = metadata.len();
    if size > PDF_LIMIT as u64 {
        return Err(bad_request("PDF exceeds 16 MB preview limit"));
    }
    let mut header = [0u8; 5];
    let mut read = 0;
    while read < header.len() {
        let n = file.read(&mut header[read..]).map_err(internal)?;
        if n == 0 {
            break;
        }
        read += n;
    }
    if read < 5 || &header != b"%PDF-" {
        return Err(bad_request("File is not a valid PDF"));
    }
    file.seek(SeekFrom::Start(0)).map_err(internal)?;
    let name = resolved
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("document.pdf")
        .to_owned();
    Ok((file, size, name))
}

fn preview_relative(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn valid_preview_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !has_git_component(path)
        && path.components().all(|part| match part {
            Component::ParentDir => false,
            Component::Normal(name) => valid_preview_name(&name.to_string_lossy()),
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::UNC(_, _)
                ) && !prefix.as_os_str().to_string_lossy().contains('\0')
            }
            _ => true,
        })
        && (!matches!(
            path.components().next(),
            Some(Component::Prefix(_)) | Some(Component::RootDir)
        ) || path.is_absolute())
}

#[cfg(not(windows))]
fn valid_preview_name(name: &str) -> bool {
    !name.contains('\0')
}

#[cfg(windows)]
fn valid_preview_name(name: &str) -> bool {
    if name.ends_with(['.', ' ']) || name.contains(['\0', ':', '<', '>', '"', '|', '?', '*']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn check_preview_target(path: &Path, cwd: Option<&Path>) -> Result<()> {
    if !path.is_absolute() || !valid_preview_path(path) {
        return Err(bad_request("Invalid file preview path"));
    }
    if cwd.is_some_and(|cwd| !path.starts_with(cwd)) {
        return Err(bad_request("Path is outside the workspace"));
    }
    Ok(())
}

#[cfg(windows)]
fn opened_file_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let handle = file.as_raw_handle();
    let len = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut path = vec![0; len as usize];
    let count = unsafe { GetFinalPathNameByHandleW(handle, path.as_mut_ptr(), len, 0) };
    if count == 0 {
        return Err(io::Error::last_os_error());
    }
    if count >= len {
        return Err(io::Error::other("File path changed while opening"));
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..count as usize])))
}

#[cfg(target_os = "linux")]
fn opened_file_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;

    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn opened_file_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::{
        ffi::CStr,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };

    let mut path = [0 as libc::c_char; libc::MAXPATHLEN as usize];
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn opened_file_path(_file: &fs::File) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "File preview is unavailable on this platform",
    ))
}

fn text_preview(data: &[u8], extension: &str) -> FilePreviewContent {
    let binary = || unsupported("Binary file cannot be previewed");
    let truncated = data.len() > TEXT_LIMIT;
    if data
        .iter()
        .any(|byte| *byte < b' ' && !matches!(byte, b'\n' | b'\r' | b'\t' | 0x0c))
    {
        return binary();
    }
    let text = match std::str::from_utf8(data) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&data[..error.valid_up_to()]).expect("validated UTF-8 prefix")
        }
        Err(_) => return binary(),
    };
    let mut end = text.len().min(TEXT_LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let language = match extension {
        "rs" => Some("rust"),
        "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "json" | "jsonl" => Some("json"),
        "md" | "markdown" => Some("markdown"),
        "toml" => Some("toml"),
        "yml" | "yaml" => Some("yaml"),
        "py" => Some("python"),
        "css" => Some("css"),
        "html" | "htm" | "xml" | "svg" => Some("xml"),
        "sh" | "bash" | "zsh" => Some("bash"),
        "ps1" | "psm1" => Some("powershell"),
        "sql" => Some("sql"),
        "go" => Some("go"),
        "java" => Some("java"),
        "c" | "h" => Some("c"),
        "cc" | "cpp" | "hpp" => Some("cpp"),
        _ => None,
    };
    FilePreviewContent::Text {
        text: text[..end].into(),
        language: language.map(str::to_owned),
        truncated,
    }
}

fn unsupported(reason: &str) -> FilePreviewContent {
    FilePreviewContent::Unsupported {
        reason: reason.into(),
    }
}

#[derive(Default)]
struct Capture {
    data: Vec<u8>,
    binary: bool,
    truncated: bool,
}

impl Capture {
    fn append(&mut self, bytes: &[u8], limit: usize) {
        let available = limit.saturating_sub(self.data.len()).min(bytes.len());
        self.data.extend_from_slice(&bytes[..available]);
        self.binary |= bytes.contains(&0);
        self.truncated |= available < bytes.len();
    }

    fn line(&self) -> &str {
        std::str::from_utf8(&self.data)
            .unwrap_or_default()
            .trim_end_matches(['\n', '\r'])
    }

    fn text(self, truncated: &mut bool) -> String {
        let mut text = String::from_utf8_lossy(&self.data).into_owned();
        *truncated |= self.truncated || text.len() > TEXT_LIMIT;
        if text.len() > TEXT_LIMIT {
            let mut end = TEXT_LIMIT;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        text
    }
}

async fn capture_async(mut reader: impl AsyncRead + Unpin, limit: usize) -> io::Result<Capture> {
    let mut result = Capture::default();
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            return Ok(result);
        }
        result.append(&chunk[..count], limit);
    }
}

fn read_diff_file(path: &Path) -> Result<Option<Capture>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(internal(error)),
    };
    if !metadata.is_file() {
        return Err(bad_request("Expected a regular file"));
    }
    let mut file = fs::File::open(path).map_err(internal)?;
    let mut data = Capture::default();
    let mut chunk = [0; 8192];
    loop {
        let count = file.read(&mut chunk).map_err(internal)?;
        if count == 0 {
            return Ok(Some(data));
        }
        data.append(&chunk[..count], TEXT_LIMIT);
    }
}

fn status_files(data: &[u8]) -> Vec<GitFileChange> {
    let mut records = data.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(record) = records.next().filter(|record| record.len() > 3) {
        let code = &record[..2];
        let status = if code == b"??" {
            "untracked"
        } else if code.contains(&b'R') || code.contains(&b'C') {
            records.next();
            "renamed"
        } else if code.contains(&b'D') {
            "deleted"
        } else if code.contains(&b'A') {
            "added"
        } else if code.contains(&b'M') {
            "modified"
        } else {
            "other"
        };
        files.push(GitFileChange {
            path: String::from_utf8_lossy(&record[3..]).into_owned(),
            status: status.into(),
            additions: None,
            deletions: None,
        });
        if files.len() == 500 {
            break;
        }
    }
    files
}

fn apply_stats(files: &mut [GitFileChange], data: &[u8]) {
    let mut by_path = files
        .iter_mut()
        .map(|file| (file.path.clone(), file))
        .collect::<std::collections::HashMap<_, _>>();
    let mut records = data.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(deleted), Some(mut path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if path.is_empty() {
            records.next();
            let Some(destination) = records.next() else {
                break;
            };
            path = destination;
        }
        if let Some(file) = by_path.get_mut(String::from_utf8_lossy(path).as_ref()) {
            file.additions = std::str::from_utf8(added)
                .ok()
                .and_then(|count| count.parse().ok());
            file.deletions = std::str::from_utf8(deleted)
                .ok()
                .and_then(|count| count.parse().ok());
        }
    }
}

fn has_git_component(path: &Path) -> bool {
    path.iter().any(|part| part.eq_ignore_ascii_case(".git"))
}

fn relative_path(path: &str) -> Result<PathBuf> {
    let path_buf = Path::new(path);
    if !path_buf
        .components()
        .any(|part| matches!(part, Component::Normal(_)))
        || path_buf
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        || path.contains('\0')
        || (cfg!(windows) && path.contains(':'))
        || has_git_component(path_buf)
    {
        return Err(bad_request(
            "Expected a file path relative to the repository root",
        ));
    }
    Ok(path_buf
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .collect())
}

fn contained_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let target = root.join(path);
    let mut existing = target.as_path();
    loop {
        match fs::canonicalize(existing) {
            Ok(canonical) => {
                let canonical = files::display_path(canonical);
                if !canonical.starts_with(root) {
                    return Err(bad_request("Path is outside the workspace"));
                }
                let suffix = target.strip_prefix(existing).map_err(internal)?;
                return if suffix.as_os_str().is_empty() {
                    Ok(canonical)
                } else {
                    Ok(canonical.join(suffix))
                };
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(existing).is_err() =>
            {
                existing = existing
                    .parent()
                    .ok_or_else(|| bad_request("Invalid workspace path"))?;
            }
            Err(_) => return Err(bad_request("Invalid workspace path")),
        }
    }
}

pub(crate) fn open_external(params: OpenExternalParams, editor: Option<&str>) -> Result<()> {
    let raw_cwd = params.cwd.trim();
    let (cwd, path) = if raw_cwd.is_empty() {
        let raw_path = params
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| bad_request("Expected a workspace directory or absolute path"))?;
        let expanded = expand_tilde(raw_path)?;
        if !expanded.is_absolute() {
            return Err(bad_request("Relative path requires a workspace directory"));
        }
        let resolved = fs::canonicalize(&expanded)
            .map(files::display_path)
            .map_err(|_| bad_request("Path does not exist"))?;
        let base = if resolved.is_dir() {
            resolved.clone()
        } else {
            resolved
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| resolved.clone())
        };
        (base, Some(resolved))
    } else {
        let cwd = files::directory(Path::new(raw_cwd))?;
        let path = params
            .path
            .as_deref()
            .map(|raw| {
                let path = expand_tilde(raw)?;
                if !path.is_absolute()
                    && (path.has_root()
                        || matches!(path.components().next(), Some(Component::Prefix(_))))
                {
                    return Err(bad_request("Invalid workspace path"));
                }
                let resolved = fs::canonicalize(cwd.join(&path))
                    .map(files::display_path)
                    .map_err(|_| bad_request("Workspace path does not exist"))?;
                if !resolved.starts_with(&cwd) {
                    return Err(bad_request("Path is outside the workspace"));
                }
                Ok(resolved)
            })
            .transpose()?;
        (cwd, path)
    };
    match params.target {
        OpenTarget::Folder => match path.as_deref() {
            Some(target) if target.is_file() => reveal_file(target, &cwd).map_err(internal),
            Some(target) if target.is_dir() => open_folder(target).map_err(internal),
            _ => open_folder(&cwd).map_err(internal),
        },
        OpenTarget::Terminal => open_terminal(&cwd).map_err(internal),
        OpenTarget::Editor => {
            let target = path.as_deref().unwrap_or(&cwd);
            let editors: &[&str] = match editor.unwrap_or("auto") {
                "auto" => &["cursor", "code", "zed"],
                "cursor" => &["cursor"],
                "code" => &["code"],
                "zed" => &["zed"],
                "system" => &[],
                _ => return Err(bad_request("Unknown external editor")),
            };
            if let Some((name, program)) = editors
                .iter()
                .find_map(|name| editor_program(name).map(|program| (*name, program)))
            {
                let mut args = Vec::new();
                let mut location = target.as_os_str().to_owned();
                if path.is_some() {
                    if name != "zed" {
                        args.push("-g".into());
                    }
                    if let Some(line) = params.line {
                        location.push(format!(":{line}"));
                    }
                }
                args.push(location);
                return launch(&program, &args, &cwd).map_err(internal);
            }
            if !editors.is_empty() && editor.is_some_and(|name| name != "auto") {
                return Err(bad_request("Configured external editor was not found"));
            }
            if path.is_some() && is_executable_file(target) {
                return Err(bad_request(
                    "Refusing to launch an executable with the system opener; choose an editor in Settings",
                ));
            }
            open_in_system(target).map_err(internal)
        }
    }
}

fn expand_tilde(raw: &str) -> Result<PathBuf> {
    if raw == "~" {
        return std::env::home_dir().ok_or_else(|| bad_request("Home directory unavailable"));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = std::env::home_dir().ok_or_else(|| bad_request("Home directory unavailable"))?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn is_executable_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "bat"
            | "cmd"
            | "com"
            | "msi"
            | "ps1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "lnk"
            | "scr"
            | "pif"
            | "app"
            | "command"
            | "sh"
            | "desktop"
            | "run"
    )
}

fn editor_program(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            #[cfg(windows)]
            {
                let executable = dir.join(format!("{name}.exe"));
                if executable.is_file() {
                    return Some(executable);
                }
                let shim = dir.join(format!("{name}.cmd"));
                let bundled = dir.parent()?.join(match name {
                    "code" => "Code.exe",
                    "cursor" => "Cursor.exe",
                    _ => "zed.exe",
                });
                (shim.is_file() && bundled.is_file()).then_some(bundled)
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                let executable = dir.join(name);
                let metadata = executable.metadata().ok()?;
                (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                    .then_some(executable)
            }
        })
}

fn open_folder(cwd: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    launch(Path::new(program), &[cwd.as_os_str().to_owned()], cwd)
}

fn reveal_file(file: &Path, fallback_dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut arg = OsString::from("/select,\"");
        arg.push(file.as_os_str());
        arg.push("\"");
        let child = Command::new("explorer.exe")
            .raw_arg(arg)
            .current_dir(fallback_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        drop(child);
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        launch(
            Path::new("open"),
            &[OsString::from("-R"), file.as_os_str().to_owned()],
            fallback_dir,
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        open_folder(file.parent().unwrap_or(fallback_dir))
    }
}

#[cfg(windows)]
fn open_terminal(cwd: &Path) -> io::Result<()> {
    use std::os::windows::process::CommandExt;

    launch(
        Path::new("wt.exe"),
        &["-d".into(), cwd.as_os_str().into()],
        cwd,
    )
    .or_else(|_| {
        for program in ["powershell.exe", "pwsh.exe"] {
            match Command::new(program)
                .current_dir(cwd)
                .creation_flags(0x00000010)
                .spawn()
            {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No terminal application found",
        ))
    })
}

#[cfg(target_os = "macos")]
fn open_terminal(cwd: &Path) -> io::Result<()> {
    launch(
        Path::new("open"),
        &["-a".into(), "Terminal".into(), cwd.as_os_str().into()],
        cwd,
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_terminal(cwd: &Path) -> io::Result<()> {
    for (program, directory_flag) in [
        ("x-terminal-emulator", None),
        ("gnome-terminal", Some("--working-directory")),
        ("konsole", Some("--workdir")),
        ("alacritty", Some("--working-directory")),
        ("kitty", Some("--directory")),
        ("xterm", None),
    ] {
        let args = directory_flag.map(|flag| [OsString::from(flag), cwd.as_os_str().into()]);
        match launch(
            Path::new(program),
            args.as_ref().map_or(&[][..], |args| &args[..]),
            cwd,
        ) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No terminal application found",
    ))
}

fn launch(program: &Path, args: &[OsString], cwd: &Path) -> io::Result<()> {
    let mut command = Command::new(program);
    #[cfg(target_os = "linux")]
    verre_agent_api::process::remove_appimage_environment(&mut command);
    let child = command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    #[cfg(unix)]
    std::thread::spawn(move || {
        let _ = { child }.wait();
    });
    #[cfg(windows)]
    drop(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use verre_proto::rpc::ErrorCode;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn previews_utf8_source_images_and_unsupported_files() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = files::normalize(temp.path());
        let mut source = "x".repeat(TEXT_LIMIT - 1);
        source.push_str("🙂\n");
        fs::write(cwd.join("source.rs"), &source).unwrap();
        let result = read_file(Some(&cwd), "./source.rs", true).unwrap();
        assert_eq!(result.path, "source.rs");
        assert_eq!(result.resolved_path, "source.rs");
        assert_eq!(result.size_bytes, source.len() as u64);
        assert_eq!(
            result.content,
            FilePreviewContent::Text {
                text: "x".repeat(TEXT_LIMIT - 1),
                language: Some("rust".into()),
                truncated: true,
            }
        );
        let svg = "<svg><script>example()</script></svg>";
        fs::write(cwd.join("sample.svg"), svg).unwrap();
        fs::create_dir(cwd.join("looks.js")).unwrap();
        let folder = read_file(Some(&cwd), "looks.js", true).unwrap();
        assert_eq!(folder.content, FilePreviewContent::Directory {});
        assert_eq!(folder.resolved_path, "looks.js");
        fs::write(cwd.join("Makefile"), "all:\n").unwrap();
        assert!(matches!(
            read_file(Some(&cwd), "Makefile", false).unwrap().content,
            FilePreviewContent::Text { .. }
        ));
        assert_eq!(
            read_file(Some(&cwd), "sample.svg", false).unwrap().content,
            FilePreviewContent::Text {
                text: svg.into(),
                language: Some("xml".into()),
                truncated: false,
            }
        );
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1X8AAAAASUVORK5CYII=";
        fs::write(cwd.join("image.png"), STANDARD.decode(png).unwrap()).unwrap();
        assert_eq!(
            read_file(Some(&cwd), "image.png", true).unwrap().content,
            FilePreviewContent::Image {
                mime_type: "image/png".into(),
                base64: png.into()
            }
        );
        for (name, data) in [
            ("invalid.png", b"text in a PNG file".as_slice()),
            ("binary.bin", b"text\0with NUL".as_slice()),
            ("invalid.txt", b"invalid \xff".as_slice()),
        ] {
            fs::write(cwd.join(name), data).unwrap();
            assert_eq!(
                read_file(Some(&cwd), name, true).unwrap().content,
                unsupported("Binary file cannot be previewed"),
            );
        }
        let image = fs::OpenOptions::new()
            .write(true)
            .open(cwd.join("image.png"))
            .unwrap();
        image.set_len(IMAGE_LIMIT as u64 + 1).unwrap();
        drop(image);
        assert_eq!(
            read_file(Some(&cwd), "image.png", true).unwrap().content,
            unsupported("Image exceeds 4 MB preview limit"),
        );

        let pdf_bytes = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF\n";
        fs::write(cwd.join("doc.pdf"), pdf_bytes).unwrap();
        assert_eq!(
            read_file(Some(&cwd), "doc.pdf", true).unwrap().content,
            FilePreviewContent::Pdf {}
        );
        let (mut file, size, name) = open_pdf(Some(&cwd), "doc.pdf", true).unwrap();
        let mut streamed = Vec::new();
        file.read_to_end(&mut streamed).unwrap();
        assert_eq!(streamed, pdf_bytes);
        assert_eq!(size, pdf_bytes.len() as u64);
        assert_eq!(name, "doc.pdf");

        fs::write(cwd.join("fake.pdf"), b"not a pdf").unwrap();
        assert_eq!(
            read_file(Some(&cwd), "fake.pdf", true).unwrap().content,
            unsupported("Binary file cannot be previewed")
        );
        assert!(open_pdf(Some(&cwd), "fake.pdf", true).is_err());

        let big_pdf = fs::OpenOptions::new()
            .write(true)
            .open(cwd.join("doc.pdf"))
            .unwrap();
        big_pdf.set_len(PDF_LIMIT as u64 + 1).unwrap();
        drop(big_pdf);
        assert_eq!(
            read_file(Some(&cwd), "doc.pdf", true).unwrap().content,
            unsupported("PDF exceeds 16 MB preview limit")
        );
        assert!(open_pdf(Some(&cwd), "doc.pdf", true).is_err());
    }

    #[test]
    fn preview_requires_an_allowed_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = files::normalize(temp.path());
        let cwd = root.join("project");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::write(cwd.join(".git/config"), "metadata").unwrap();
        fs::write(cwd.join("sample.txt"), "workspace").unwrap();
        let outside = root.join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        for path in [
            ".git/config",
            ".GIT/config",
            "../outside.txt",
            "any/../sample.txt",
            "missing",
        ] {
            for remote in [false, true] {
                assert_eq!(
                    read_file(Some(&cwd), path, remote).unwrap_err().code,
                    ErrorCode::BadRequest
                );
            }
        }
        let absolute = cwd.join("sample.txt");
        let absolute = absolute.to_str().unwrap();
        assert_eq!(
            read_file(Some(&cwd), absolute, true).unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            read_file(Some(&cwd), absolute, false)
                .unwrap()
                .resolved_path,
            absolute
        );
        assert_eq!(
            read_file(None, outside.to_str().unwrap(), false)
                .unwrap()
                .size_bytes,
            7
        );
        assert_eq!(
            read_file(None, cwd.join(".git/config").to_str().unwrap(), false)
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            read_file(None, "sample.txt", true).unwrap_err().code,
            ErrorCode::BadRequest
        );

        #[cfg(windows)]
        for path in [
            "sample.txt:stream",
            "NUL.txt",
            r"\\.\NUL",
            r"\\?\C:\file.txt",
            "C:file.txt",
            ".git./config",
        ] {
            assert_eq!(
                read_file(Some(&cwd), path, false).unwrap_err().code,
                ErrorCode::BadRequest
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            symlink(&outside, cwd.join("escape")).unwrap();
            symlink(cwd.join(".git/config"), cwd.join("metadata")).unwrap();
            symlink(cwd.join("sample.txt"), cwd.join("alias")).unwrap();
            for path in ["escape", "metadata"] {
                assert_eq!(
                    read_file(Some(&cwd), path, true).unwrap_err().code,
                    ErrorCode::BadRequest
                );
            }
            assert_eq!(
                read_file(Some(&cwd), "alias", true).unwrap().resolved_path,
                "sample.txt"
            );
        }
    }

    #[tokio::test]
    async fn worktree_list_identifies_main_linked_and_detached_checkouts() {
        let temp = tempfile::tempdir().unwrap();
        assert!(Repository::discover_worktrees(temp.path())
            .await
            .unwrap()
            .is_none());
        let main = temp.path().join("main repo");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "--initial-branch=verre-main"]);
        git(
            &main,
            &[
                "-c",
                "user.name=Verre Test",
                "-c",
                "user.email=verre-test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "Initial",
            ],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "verre-linked",
                "../linked checkout",
            ],
        );
        git(&main, &["worktree", "add", "--detach", "../detached"]);
        let linked = files::normalize(&temp.path().join("linked checkout"));
        fs::create_dir(linked.join("nested")).unwrap();
        let index = fs::read(main.join(".git/index")).unwrap();
        let worktrees = Repository::discover(&linked.join("nested"))
            .await
            .unwrap()
            .unwrap()
            .worktrees()
            .await
            .unwrap();
        assert!(worktrees.is_repo);
        assert_eq!(worktrees.worktrees.len(), 3);
        let first = &worktrees.worktrees[0];
        assert_eq!(worktrees.main_root.as_deref(), Some(first.path.as_str()));
        assert_eq!(
            files::normalize(Path::new(&first.path)),
            files::normalize(&main)
        );
        assert!(first.is_main && !first.is_current && !first.detached);
        assert_eq!(first.branch.as_deref(), Some("verre-main"));
        assert!(first.head.is_some());
        let current = worktrees
            .worktrees
            .iter()
            .find(|entry| entry.is_current)
            .unwrap();
        assert_eq!(files::normalize(Path::new(&current.path)), linked);
        assert_eq!(current.branch.as_deref(), Some("verre-linked"));
        assert_eq!(current.head, first.head);
        assert!(!current.is_main && !current.detached);
        let detached = worktrees
            .worktrees
            .iter()
            .find(|entry| entry.detached)
            .unwrap();
        assert_eq!(detached.branch, None);
        assert_eq!(detached.head, first.head);
        assert_eq!(fs::read(main.join(".git/index")).unwrap(), index);
        assert!(!main.join(".git/index.lock").exists());

        let bare = temp.path().join("bare.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare"]);
        let worktrees = Repository::discover_worktrees(&bare)
            .await
            .unwrap()
            .unwrap()
            .worktrees()
            .await
            .unwrap();
        assert_eq!(
            worktrees,
            WorktreesResult {
                is_repo: true,
                main_root: Some(files::normalize(&bare).to_string_lossy().into_owned()),
                worktrees: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn status_and_diff_cover_unborn_staged_and_unstaged_changes() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        assert_eq!(git_status(cwd).await.unwrap(), GitStatusResult::default());
        git(cwd, &["init", "--initial-branch=verre-test"]);
        git(cwd, &["config", "core.autocrlf", "false"]);
        git(cwd, &["config", "user.name", "Verre Test"]);
        git(cwd, &["config", "user.email", "verre-test@example.invalid"]);
        fs::write(cwd.join("tracked.txt"), "first\n").unwrap();
        git(cwd, &["add", "--", "tracked.txt"]);
        let unborn = git_status(cwd).await.unwrap();
        assert_eq!(unborn.branch.as_deref(), Some("verre-test"));
        assert_eq!(unborn.files[0].status, "added");
        assert_eq!(unborn.files[0].additions, Some(1));
        assert_eq!(git_diff(cwd, "tracked.txt").await.unwrap().old_text, None);

        git(cwd, &["commit", "-m", "Initial"]);
        fs::write(cwd.join("tracked.txt"), "first\nstaged\n").unwrap();
        git(cwd, &["add", "--", "tracked.txt"]);
        let index_before = fs::read(cwd.join(".git/index")).unwrap();
        fs::write(cwd.join("tracked.txt"), "first\nstaged\nunstaged\n").unwrap();
        fs::write(cwd.join("untracked.txt"), "untracked\n").unwrap();
        fs::create_dir(cwd.join("nested")).unwrap();
        let status = git_status(&cwd.join("nested")).await.unwrap();
        assert!(status.is_repo && status.dirty);
        assert_eq!(
            Path::new(status.root.as_deref().unwrap()),
            files::normalize(cwd)
        );
        assert_eq!(status.files[0].path, "tracked.txt");
        assert_eq!(status.files[0].additions, Some(2));
        assert_eq!(status.files[0].deletions, Some(0));
        assert_eq!(status.files[1].status, "untracked");
        let changed = git_diff(cwd, "tracked.txt").await.unwrap();
        assert_eq!(changed.old_text.as_deref(), Some("first\n"));
        assert_eq!(
            changed.new_text.as_deref(),
            Some("first\nstaged\nunstaged\n")
        );
        assert!(changed.diff.unwrap().contains("+unstaged"));
        assert_eq!(
            git_diff(cwd, "untracked.txt")
                .await
                .unwrap()
                .new_text
                .as_deref(),
            Some("untracked\n")
        );
        assert_eq!(fs::read(cwd.join(".git/index")).unwrap(), index_before);
        assert!(!cwd.join(".git/index.lock").exists());
        for path in ["../escape", "nested/../tracked.txt", ".git/config"] {
            assert_eq!(
                git_diff(cwd, path).await.unwrap_err().code,
                ErrorCode::BadRequest
            );
        }
    }

    #[tokio::test]
    async fn diff_caps_text_and_omits_binary_content() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        git(cwd, &["init"]);
        git(cwd, &["config", "core.autocrlf", "false"]);
        fs::write(cwd.join("large.txt"), "line\n".repeat(TEXT_LIMIT / 2)).unwrap();
        git(cwd, &["add", "large.txt"]);
        git(
            cwd,
            &[
                "-c",
                "user.name=Verre Test",
                "-c",
                "user.email=verre-test@example.invalid",
                "commit",
                "-m",
                "Initial",
            ],
        );
        fs::write(cwd.join("large.txt"), "changed\n".repeat(TEXT_LIMIT / 2)).unwrap();
        let large = git_diff(cwd, "large.txt").await.unwrap();
        assert!(large.truncated && !large.binary);
        for text in [large.old_text, large.new_text, large.diff] {
            assert_eq!(text.unwrap().len(), TEXT_LIMIT);
        }
        let mut binary = vec![b'x'; TEXT_LIMIT + 1];
        binary.push(0);
        fs::write(cwd.join("binary.bin"), binary).unwrap();
        let binary = git_diff(cwd, "binary.bin").await.unwrap();
        assert!(binary.binary && binary.truncated);
        assert!(binary.old_text.is_none() && binary.new_text.is_none() && binary.diff.is_none());
    }

    #[test]
    fn external_opener_rejects_traversal_and_unknown_editor() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("workspace");
        let outside = root.path().join("outside");
        fs::create_dir(&cwd).unwrap();
        fs::write(&outside, "").unwrap();
        let mut params = OpenExternalParams {
            cwd: cwd.to_string_lossy().into_owned(),
            target: OpenTarget::Editor,
            path: Some("../outside".into()),
            line: None,
        };
        assert_eq!(
            open_external(params.clone(), None).unwrap_err().code,
            ErrorCode::BadRequest
        );
        params.path = Some(outside.to_string_lossy().into_owned());
        assert_eq!(
            open_external(params.clone(), None).unwrap_err().code,
            ErrorCode::BadRequest
        );
        params.path = None;
        assert_eq!(
            open_external(params, Some("code --flag")).unwrap_err().code,
            ErrorCode::BadRequest
        );
        let missing = OpenExternalParams {
            cwd: String::new(),
            target: OpenTarget::Folder,
            path: Some("relative/file.txt".into()),
            line: None,
        };
        assert_eq!(
            open_external(missing, None).unwrap_err().code,
            ErrorCode::BadRequest
        );
        let exe = root.path().join("demo.exe");
        fs::write(&exe, "").unwrap();
        let blocked_exe = OpenExternalParams {
            cwd: String::new(),
            target: OpenTarget::Editor,
            path: Some(exe.to_string_lossy().into_owned()),
            line: None,
        };
        assert_eq!(
            open_external(blocked_exe, Some("system")).unwrap_err().code,
            ErrorCode::BadRequest
        );
    }
    #[test]
    fn counts_a_rename_as_one_change() {
        let data = b"R  new.txt\0old.txt\0 M a.txt\0?? b.txt\0";
        assert_eq!(count_changes(data), 3);
        assert_eq!(count_changes(b""), 0);
    }

    #[tokio::test]
    async fn detached_worktree_off_every_branch_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let base = files::display_path(fs::canonicalize(temp.path()).unwrap());
        let main = base.join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "--initial-branch=trunk"]);
        let commit = |message: &str| {
            git(
                &main,
                &[
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            )
        };
        commit("one");
        let home = base.join("home");
        fs::create_dir(&home).unwrap();
        let data = base.join("data");
        let none = |_: &Path| false;

        let reachable = base.join("reachable");
        git(
            &main,
            &["worktree", "add", "--detach", reachable.to_str().unwrap()],
        );
        let check = check_worktree_removal(&reachable, &home, &data, &none)
            .await
            .unwrap();
        assert_eq!(check.blocked_reason, None);
        assert_eq!(check.branch, None);
        assert!(!check.branch_merged);

        let stray = base.join("stray");
        git(
            &main,
            &["worktree", "add", "--detach", stray.to_str().unwrap()],
        );
        git(
            &stray,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "stray",
            ],
        );
        let check = check_worktree_removal(&stray, &home, &data, &none)
            .await
            .unwrap();
        assert!(check.blocked_reason.is_some());
        let err = remove_worktree(&stray, 0, &home, &data, &none)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(stray.is_dir());
        git(
            &main,
            &["worktree", "remove", "--force", stray.to_str().unwrap()],
        );
        git(
            &main,
            &["worktree", "remove", "--force", reachable.to_str().unwrap()],
        );
    }
}
