//! M0-P3: the core starts a task in its own new Git worktree beside the project, without touching
//! the main folder, and refuses plainly when the folder is not a Git project.
//!
//! Fourth round (design-worktree-create-4 and design-worktree-folder): the worktree goes to
//! `<parent>/shipment-worktrees/<project>/<task>`, and what the user reads is true (see the last
//! section of this file). Third round (design-worktree-create-3). Creating is one plain `git worktree add <folder>
//! <branch>` after Shipment has claimed the branch (a new branch at the current commit) and made
//! its own new empty folder. Nothing else may differ from what a plain `git worktree add` does
//! for hooks, filters, submodules and sparse checkout. The outcome is read from Git's record: the
//! worktree record at our folder on our branch, and the index file of that worktree. Undo removes
//! only an empty folder this request made, an empty container it made, and our branch while it
//! has not moved and no worktree record is on it; whatever stays is named in the error or, when
//! the create goes on under the next number, in the warning.
//!
//! The tests that need a misbehaving Git run again in a child process whose PATH starts with a
//! stand-in `git` (see the stand-in section). Assumptions for the builder: A1 is the environment
//! variable `SHIPMENT_WORKTREE_GIT_TIMEOUT_MS` (a limit in milliseconds for every Git call that
//! changes something, honoured by builds with debug assertions) and A2 is
//! `SHIPMENT_WORKTREE_LOCK_WAIT_MS` (how long a create waits for another create in the project).
//! The request gate (flag off, paired device) lives in the request handler and is checked by
//! reading it, not here.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        Condvar, Mutex, Once, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use verre_proto::rpc::WorktreeCreateParams;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A scratch area: `<tmp>/shipment-p3-<unique>/` holding the project and its sibling worktrees.
struct Scratch {
    base: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        isolate_git();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("shipment-p3-{}-{n}-{nanos}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        Self {
            base: base.canonicalize().unwrap(),
        }
    }

    fn project(&self) -> PathBuf {
        self.base.join("proj")
    }

    /// The folder shared by every project beside each other.
    fn outer(&self) -> PathBuf {
        self.base.join("shipment-worktrees")
    }

    /// The folder of this project's worktrees.
    fn worktrees(&self) -> PathBuf {
        self.outer().join("proj")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let project = self.project();
        if project.join(".git").exists() {
            let _ = Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(["worktree", "prune"])
                .output();
        }
        remove_tree(&self.base);
    }
}

fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    clear_readonly(&entry.path());
                }
            }
        }
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()
        .expect("git must be installed to run these tests");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository on `main` with one commit: `hello.txt` and `src/lib.txt`.
fn make_repo(scratch: &Scratch) -> PathBuf {
    let project = scratch.project();
    make_repo_at(&project);
    project
}

fn make_repo_at(project: &Path) {
    fs::create_dir_all(project.join("src")).unwrap();
    git(project, &["init", "-q", "-b", "main"]);
    fs::write(project.join("hello.txt"), "hello\n").unwrap();
    fs::write(project.join("src").join("lib.txt"), "lib\n").unwrap();
    git(project, &["add", "."]);
    git(project, &["commit", "-q", "-m", "first"]);
}

fn core() -> (std::sync::Arc<verre_core::Core>, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "shipment-p3-core-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let home = verre_core::home::Home::open(root.join(".verre"), root.clone()).unwrap();
    // An empty agent registry: if branch naming needed a model, it could not work here.
    let registry = verre_core::registry::Registry::new(Vec::<
        std::sync::Arc<dyn verre_agent_api::Agent>,
    >::new())
    .unwrap();
    (verre_core::Core::new(home, registry), root)
}

fn create(
    cwd: &Path,
    title: &str,
) -> verre_agent_api::Result<verre_proto::rpc::WorktreeCreateResult> {
    let (core, root) = core();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        core.create_worktree(WorktreeCreateParams {
            cwd: cwd.to_string_lossy().into_owned(),
            title: title.to_string(),
        })
        .await
    });
    drop(core);
    let _ = fs::remove_dir_all(root);
    if let (Err(error), Some(dir)) = (&result, std::env::var_os("STAND_IN_DIR")) {
        use std::io::Write;
        if let Ok(mut log) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(Path::new(&dir).join("errors.log"))
        {
            let _ = writeln!(log, "{error}");
        }
    }
    result
}

fn same_path(a: &str, b: &Path) -> bool {
    let a = Path::new(a)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(a));
    let b = b.canonicalize().unwrap_or_else(|_| b.to_path_buf());
    a == b
}

fn listing(dir: &Path) -> String {
    git(dir, &["ls-files"])
}

#[test]
fn s4a_ac1_new_worktree_has_own_folder_and_branch_main_unchanged() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let files_before = listing(&project);

    let made = create(&project, "Fix cart total").expect("create must succeed");

    assert_eq!(made.branch, "shipment/fix-cart-total");
    let expected = scratch.worktrees().join("fix-cart-total");
    assert!(
        same_path(&made.path, &expected),
        "path {} should be {}",
        made.path,
        expected.display()
    );
    assert!(expected.is_dir(), "worktree folder must exist");
    assert!(
        expected.join("hello.txt").is_file(),
        "committed file must be in the worktree"
    );
    assert_eq!(
        git(&expected, &["rev-parse", "--abbrev-ref", "HEAD"]),
        made.branch
    );

    let listed = git(&project, &["worktree", "list", "--porcelain"]);
    assert!(
        listed.contains(&made.branch),
        "git worktree list in main must show the branch: {listed}"
    );

    assert_eq!(
        git(&project, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
    assert_eq!(listing(&project), files_before);
}

#[test]
fn s4a_ac2_same_title_twice_gets_separate_folders_and_branches() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    let first = create(&project, "Fix cart total").expect("first create");
    let second = create(&project, "Fix cart total").expect("second create");

    assert_eq!(first.branch, "shipment/fix-cart-total");
    assert_eq!(second.branch, "shipment/fix-cart-total-2");
    assert!(same_path(
        &second.path,
        &scratch.worktrees().join("fix-cart-total-2")
    ));
    assert!(!same_path(&first.path, Path::new(&second.path)));
    assert!(Path::new(&second.path).is_dir());

    fs::write(Path::new(&first.path).join("only-in-first.txt"), "x\n").unwrap();
    assert!(!Path::new(&second.path).join("only-in-first.txt").exists());
    assert!(!project.join("only-in-first.txt").exists());
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
}

#[test]
fn s4a_ac4_not_a_git_repository_refused_nothing_created() {
    let scratch = Scratch::new();
    let plain = scratch.project();
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("note.txt"), "no git here\n").unwrap();

    let err = create(&plain, "Fix cart total").expect_err("a plain folder must be refused");

    let message = err.to_string().to_lowercase();
    assert!(
        message.contains("not a git project"),
        "reason must say the folder is not a Git project, got: {message}"
    );
    assert!(
        !scratch.outer().exists(),
        "no shipment-worktrees folder may be created"
    );
    assert!(!plain.join(".git").exists());
}

#[test]
fn s4a_ac5_branch_named_from_title_without_asking_a_model() {
    // The core below has an empty agent registry, so no agent could be asked for a name.
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    let hello = create(&project, "  Hello, World!! ").expect("hello");
    assert_eq!(hello.branch, "shipment/hello-world");

    let symbols = create(&project, "!!!").expect("symbols");
    assert_eq!(symbols.branch, "shipment/task");

    let uni = create(&project, "Ünïcode 42").expect("unicode");
    assert!(uni.branch.starts_with("shipment/"), "{}", uni.branch);
    assert!(uni.branch.contains("42"), "{}", uni.branch);
    let check = Command::new("git")
        .args(["check-ref-format", "--branch", &uni.branch])
        .output()
        .unwrap();
    assert!(check.status.success(), "{} is not a valid ref", uni.branch);
}

#[test]
fn s4a_ac1_cwd_inside_subfolder_uses_project_root() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    let made = create(&project.join("src"), "Fix cart total").expect("create from subfolder");

    assert!(
        same_path(&made.path, &scratch.worktrees().join("fix-cart-total")),
        "worktree must sit next to the repository root, got {}",
        made.path
    );
    assert!(Path::new(&made.path).join("hello.txt").is_file());
    assert!(!project.join("src").join("shipment-worktrees").exists());
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
}

/// A project with no commit yet is refused before anything is claimed. (The undo of a claim that
/// went wrong is covered by the failed checkout filter below.)
#[test]
fn s4a_ac4_project_without_a_commit_is_refused_before_anything_is_made() {
    let scratch = Scratch::new();
    let project = scratch.project();
    fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "--quiet", "--initial-branch=main"]);

    let error = create(&project, "Fix cart total")
        .expect_err("a project with no commit is refused")
        .to_string();

    assert!(
        error.to_lowercase().contains("commit"),
        "the refusal does not say that the project needs a commit: {error}"
    );
    assert!(
        !scratch.outer().exists(),
        "the shipment-worktrees folder must not be made"
    );
    let branches = git(&project, &["branch", "--list", "shipment/*"]);
    assert!(branches.trim().is_empty(), "left a branch: {branches}");
}

// ---------------------------------------------------------------------------------------------
// Repair of M0-P3 after review: cleanup may delete only what its own request made.
// ---------------------------------------------------------------------------------------------

fn listed_branches(project: &Path) -> Vec<String> {
    git(
        project,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/shipment",
        ],
    )
    .lines()
    .map(|line| line.trim().to_string())
    .filter(|line| !line.is_empty())
    .collect()
}

/// Every folder Git has a record for, as canonical paths.
fn recorded_worktrees(project: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = git(project, &["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|path| {
            Path::new(path)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(path))
        })
        .collect();
    found.sort();
    found
}

/// A path as Git wants it on the command line: no verbatim prefix and forward slashes.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\")
        .unwrap_or(&text)
        .replace('\\', "/")
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// The project has its main folder only: no extra folder, record, branch or `shipment-worktrees`.
fn assert_nothing_left(scratch: &Scratch, project: &Path) {
    assert!(
        !scratch.outer().exists(),
        "the shipment-worktrees folder was left behind: {:?}",
        sorted_names(&scratch.outer())
    );
    assert_eq!(
        listed_branches(project),
        Vec::<String>::new(),
        "a branch was left behind"
    );
    assert_eq!(
        recorded_worktrees(project),
        vec![canonical(project)],
        "a worktree record was left behind"
    );
}

#[test]
fn s4a_repair_claim_many_creates_at_once_never_damage_each_other() {
    const ROUNDS: usize = 5;
    const AT_ONCE: usize = 6;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    for round in 0..ROUNDS {
        let scratch = Scratch::new();
        let project = make_repo(&scratch);
        let (core, root) = core();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(AT_ONCE));

        let outcomes: Vec<(
            verre_agent_api::Result<verre_proto::rpc::WorktreeCreateResult>,
            bool,
        )> = runtime.block_on(async {
            let mut tasks = Vec::new();
            for index in 0..AT_ONCE {
                let core = core.clone();
                let barrier = barrier.clone();
                let cwd = project.to_string_lossy().into_owned();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    let result = core
                        .create_worktree(WorktreeCreateParams {
                            cwd,
                            title: "Fix cart total".to_string(),
                        })
                        .await;
                    // Work the user would do the moment the folder is handed back.
                    let wrote = match &result {
                        Ok(made) => {
                            fs::write(Path::new(&made.path).join("mine.txt"), index.to_string())
                                .is_ok()
                        }
                        Err(_) => true,
                    };
                    (result, wrote)
                }));
            }
            let mut done = Vec::new();
            for task in tasks {
                done.push(task.await.unwrap());
            }
            done
        });
        drop(core);
        let _ = fs::remove_dir_all(root);

        let made: Vec<_> = outcomes
            .iter()
            .filter_map(|(result, _)| result.as_ref().ok())
            .collect();
        assert!(
            !made.is_empty(),
            "round {round}: every create was refused: {:?}; left behind: branches {:?}, folders {:?}",
            outcomes
                .iter()
                .map(|(r, _)| r.as_ref().err().map(|e| e.to_string()))
                .collect::<Vec<_>>(),
            listed_branches(&project),
            sorted_names(&scratch.worktrees())
        );

        let mut branches: Vec<String> = made.iter().map(|m| m.branch.clone()).collect();
        branches.sort();
        let mut unique = branches.clone();
        unique.dedup();
        assert_eq!(
            branches, unique,
            "round {round}: two creates got one branch"
        );
        let mut folders: Vec<PathBuf> =
            made.iter().map(|m| canonical(Path::new(&m.path))).collect();
        folders.sort();
        let mut unique = folders.clone();
        unique.dedup();
        assert_eq!(folders, unique, "round {round}: two creates got one folder");

        for (index, (result, wrote)) in outcomes.iter().enumerate() {
            let Ok(made) = result else { continue };
            let folder = Path::new(&made.path);
            assert!(
                folder.is_dir() && folder.join("hello.txt").is_file(),
                "round {round}: the folder of create {index} was lost: {}",
                made.path
            );
            assert!(
                *wrote,
                "round {round}: could not write into the folder of create {index}"
            );
            assert_eq!(
                fs::read_to_string(folder.join("mine.txt")).unwrap_or_default(),
                index.to_string(),
                "round {round}: a file written into the folder of create {index} did not survive"
            );
            assert_eq!(
                git(folder, &["rev-parse", "--abbrev-ref", "HEAD"]),
                made.branch,
                "round {round}: the folder of create {index} is not on its branch"
            );
        }

        // Nothing from a refused create: only the successes have a branch, record and folder.
        assert_eq!(
            listed_branches(&project),
            branches,
            "round {round}: branches differ from the successful creates"
        );
        let mut expected_records = folders.clone();
        expected_records.push(canonical(&project));
        expected_records.sort();
        assert_eq!(
            recorded_worktrees(&project),
            expected_records,
            "round {round}: worktree records differ from the successful creates"
        );
        let mut on_disk = sorted_names(&scratch.worktrees());
        let mut expected_names: Vec<String> = folders
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        on_disk.sort();
        expected_names.sort();
        assert_eq!(
            on_disk, expected_names,
            "round {round}: folders on disk differ from the successful creates"
        );
        assert!(
            !git(&project, &["worktree", "list", "--porcelain"]).contains("prunable"),
            "round {round}: a record points at a missing folder"
        );
    }
}

// --- A stand-in for git ---------------------------------------------------------------------
//
// The core finds git through PATH. These tests must not change PATH for the other tests in the
// process, so a test that needs a misbehaving git runs itself again as a child process whose PATH
// starts with a folder holding a stand-in `git`. The stand-in is compiled once by `rustc` while the
// tests run. It passes every call to the real git, unless the test has armed it with rules. A rule
// says: for this git subcommand (and, when a needle is given, an argument equal to it, or one that
// starts with it when it is a `--` option), do this before, after or
// instead of the real call, at most N times for the rule's group. Lines in `rules`:
//
//   group|subcommand|needle|when|action|arg1|arg2|times
//
// when: before | after | instead. action: fail (exit 128), hang (until the caller kills it),
// write (file arg1 gets text arg2), mkdir (folder arg1 is made), foreign-add (another program
// registers its own worktree, on branch arg1, at the folder of a `git worktree add` call, and puts
// theirs.txt in it), elsewhere (another program checks the branch of a `git worktree add` call
// out at folder arg1), vanish (the stand-in git renames itself, so git cannot be started from
// its path any more), rmdir (the empty folder arg1 is removed), refuse (Git's text arg1, in which
// `\n` is a line break, goes to stderr and the call exits 128), half-add (a `git worktree add`
// call registers the worktree without filling it, so that there is a record and no index, writes
// arg1 to stderr and exits 128), link-fail (our new empty folder of a `git worktree add` call is
// replaced by a link to folder arg1, its path is noted in `linked`, and the call exits 128),
// translate (the real call runs, and the line of its error output that starts with "Preparing
// worktree" is replaced by arg1, so that it is the first line there and no English one is left;
// `translated` is written when that happened).
// In arg1 and arg2, $FOLDER is the folder and $BRANCH the branch of a `git worktree add` call,
// $PROJECT is the project, $OUTER the folder `shipment-worktrees` beside it and $WORKTREES
// `$OUTER/<project name>`. A group whose name starts with `late-` applies only after a `git
// worktree add` call has finished. The stand-in writes only below the scratch folder the test
// names in `scope`. Every call is logged in `calls.log` (arguments) and `lcall.log` (the value of
// LC_ALL it got, then `|`, then the arguments).

const STAND_IN_SOURCE: &str = r##"
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{exit, Command},
    thread,
    time::{Duration, Instant},
};

struct Rule {
    group: String,
    sub: String,
    needle: String,
    when: String,
    action: String,
    a1: String,
    a2: String,
    times: u32,
}

fn norm(text: &str) -> String {
    let t = text.replace('\\', "/").replace("//?/", "");
    t.replace("/private/var/", "/var/").replace("/private/tmp/", "/tmp/").to_lowercase()
}

fn subcommand(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "-C" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => return Some(i),
        }
    }
    None
}

fn workdir(args: &[String]) -> PathBuf {
    let mut dir = env::current_dir().unwrap_or_default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-C" => {
                if let Some(next) = args.get(i + 1) {
                    dir = dir.join(next);
                }
                i += 2;
            }
            "-c" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => break,
        }
    }
    dir
}

fn parse_rules(dir: &Path) -> Vec<Rule> {
    let text = fs::read_to_string(dir.join("rules")).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.splitn(8, '|').collect();
            if f.len() != 8 {
                return None;
            }
            Some(Rule {
                group: f[0].to_string(),
                sub: f[1].to_string(),
                needle: f[2].to_string(),
                when: f[3].to_string(),
                action: f[4].to_string(),
                a1: f[5].to_string(),
                a2: f[6].to_string(),
                times: f[7].trim().parse().unwrap_or(1),
            })
        })
        .collect()
}

fn expand(text: &str, args: &[String], wd: &Path, dir: &Path) -> String {
    let folder = if args.len() >= 2 {
        wd.join(&args[args.len() - 2]).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let branch = args.last().cloned().unwrap_or_default();
    let project = fs::read_to_string(dir.join("project")).unwrap_or_default();
    let project = project.trim().to_string();
    let (parent, name) = project.rsplit_once('/').unwrap_or(("", project.as_str()));
    let outer = format!("{parent}/shipment-worktrees");
    let worktrees = format!("{outer}/{name}");
    text.replace("$FOLDER", &folder)
        .replace("$BRANCH", &branch)
        .replace("$WORKDIR", &wd.to_string_lossy())
        .replace("$WORKTREES", &worktrees)
        .replace("$OUTER", &outer)
        .replace("$PROJECT", &project)
}

#[cfg(unix)]
fn make_link(target: &str, link: &str) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn make_link(target: &str, link: &str) -> bool {
    let plain = |text: &str| text.replace('/', "\\").replace("\\\\?\\", "");
    Command::new("cmd")
        .args(["/c", "mklink", "/J", plain(link).as_str(), plain(target).as_str()])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn in_scope(path: &str, dir: &Path) -> bool {
    let scope = fs::read_to_string(dir.join("scope")).unwrap_or_default();
    let scope = norm(scope.trim());
    !scope.is_empty() && norm(path).starts_with(&scope)
}

fn act(rule: &Rule, args: &[String], wd: &Path, dir: &Path, real: &str) {
    let a1 = expand(&rule.a1, args, wd, dir);
    let a2 = expand(&rule.a2, args, wd, dir);
    match rule.action.as_str() {
        "fail" => {
            eprintln!("fatal: stand-in git refuses this call");
            exit(128);
        }
        "hang" => {
            let _ = fs::write(dir.join(format!("hanging-{}", rule.group)), "");
            let start = Instant::now();
            while dir.exists() && !dir.join("over").exists() && start.elapsed() < Duration::from_secs(25) {
                thread::sleep(Duration::from_millis(100));
            }
            eprintln!("fatal: stand-in git gave up waiting");
            exit(128);
        }
        "write" => {
            if !in_scope(&a1, dir) {
                eprintln!("stand-in: refusing to write outside the scratch area: {a1}");
                exit(99);
            }
            if let Some(parent) = Path::new(&a1).parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::write(&a1, a2.as_bytes()).is_err() {
                eprintln!("stand-in: could not write {a1}");
                exit(98);
            }
        }
        "mkdir" => {
            if !in_scope(&a1, dir) {
                eprintln!("stand-in: refusing to make a folder outside the scratch area: {a1}");
                exit(99);
            }
            if fs::create_dir_all(&a1).is_err() {
                eprintln!("stand-in: could not make {a1}");
                exit(98);
            }
        }
        "elsewhere" => {
            let project = expand("$PROJECT", args, wd, dir);
            if !in_scope(&a1, dir) || !in_scope(&project, dir) {
                eprintln!("stand-in: refusing to add a worktree outside the scratch area");
                exit(99);
            }
            let made = Command::new(real)
                .args(["-C", project.as_str(), "worktree", "add", "-q", a1.as_str(), a2.as_str()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !made {
                eprintln!("stand-in: the branch could not be checked out elsewhere");
                exit(97);
            }
        }
        "rmdir" => {
            if !in_scope(&a1, dir) {
                eprintln!("stand-in: refusing to remove a folder outside the scratch area: {a1}");
                exit(99);
            }
            if fs::remove_dir(&a1).is_err() {
                eprintln!("stand-in: could not remove {a1}");
                exit(98);
            }
        }
        "refuse" => {
            eprintln!("{}", a1.replace("\\n", "\n"));
            exit(128);
        }
        "half-add" => {
            let folder = expand("$FOLDER", args, wd, dir);
            let project = expand("$PROJECT", args, wd, dir);
            let branch = expand("$BRANCH", args, wd, dir);
            if !in_scope(&folder, dir) || !in_scope(&project, dir) {
                eprintln!("stand-in: refusing to add a worktree outside the scratch area");
                exit(99);
            }
            let made = Command::new(real)
                .args(["-C", project.as_str(), "worktree", "add", "-q", "--no-checkout", folder.as_str(), branch.as_str()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !made {
                eprintln!("stand-in: the worktree could not be registered");
                exit(97);
            }
            eprintln!("{a1}");
            exit(128);
        }
        "link-fail" => {
            let folder = expand("$FOLDER", args, wd, dir);
            if !in_scope(&folder, dir) || !in_scope(&a1, dir) {
                eprintln!("stand-in: refusing to replace a folder outside the scratch area");
                exit(99);
            }
            if fs::remove_dir(&folder).is_err() {
                eprintln!("stand-in: could not remove {folder}");
                exit(96);
            }
            if !make_link(&a1, &folder) {
                eprintln!("stand-in: could not make a link at {folder}");
                exit(95);
            }
            let _ = fs::write(dir.join("linked"), folder.as_bytes());
            eprintln!("fatal: stand-in git gave up while it was making the folder");
            exit(128);
        }
        "translate" => {
            let out = Command::new(real).args(args).output();
            let Ok(out) = out else {
                eprintln!("stand-in: could not run git");
                exit(97);
            };
            let _ = std::io::stdout().write_all(&out.stdout);
            let text = String::from_utf8_lossy(&out.stderr).into_owned();
            let mut replaced = false;
            let mut lines: Vec<String> = Vec::new();
            for line in text.lines() {
                if !replaced && line.starts_with("Preparing worktree") {
                    replaced = true;
                    lines.push(a1.clone());
                } else {
                    lines.push(line.to_string());
                }
            }
            if replaced {
                let _ = fs::write(dir.join("translated"), "yes");
            }
            for line in lines {
                eprintln!("{line}");
            }
            exit(out.status.code().unwrap_or(1));
        }
        "vanish" => {
            if let Ok(me) = env::current_exe() {
                let mut moved = me.clone().into_os_string();
                moved.push(".moved");
                if fs::rename(&me, PathBuf::from(moved)).is_err() {
                    eprintln!("stand-in: could not move itself away");
                    exit(96);
                }
            }
        }
        "foreign-add" => {
            let folder = expand("$FOLDER", args, wd, dir);
            let project = expand("$PROJECT", args, wd, dir);
            if !in_scope(&folder, dir) || !in_scope(&project, dir) {
                eprintln!("stand-in: refusing to add a worktree outside the scratch area");
                exit(99);
            }
            let made = Command::new(real)
                .args(["-C", project.as_str(), "worktree", "add", "-q", "-b", a1.as_str(), folder.as_str(), "HEAD"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !made {
                eprintln!("stand-in: the other worktree could not be made");
                exit(97);
            }
            let _ = fs::write(Path::new(&folder).join("theirs.txt"), "theirs");
        }
        _ => {}
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let dir = PathBuf::from(env::var("STAND_IN_DIR").unwrap());
    let real = env::var("STAND_IN_REAL_GIT").unwrap();
    if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(dir.join("calls.log")) {
        let _ = writeln!(log, "{}", args.join(" "));
    }
    if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(dir.join("lcall.log")) {
        let lc = env::var("LC_ALL").unwrap_or_else(|_| "<unset>".to_string());
        let _ = writeln!(log, "{lc}|{}", args.join(" "));
    }
    let rules = parse_rules(&dir);
    let mut after: Vec<&Rule> = Vec::new();
    if dir.join("armed").exists() {
        if let Some(at) = subcommand(&args) {
            let wd = workdir(&args);
            let line = args.join(" ");
            for rule in &rules {
                let needle_found = rule.needle.is_empty()
                    || args[at + 1..].iter().any(|a| {
                        *a == rule.needle
                            || (rule.needle.starts_with("--") && a.starts_with(&rule.needle))
                    });
                if !(rule.sub == "*" || rule.sub == args[at]) || !needle_found {
                    continue;
                }
                if rule.group.starts_with("late-") && !dir.join("added").exists() {
                    continue;
                }
                let counter = dir.join(format!("fired-{}", rule.group));
                let seen: u32 = fs::read_to_string(&counter).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
                if seen >= rule.times {
                    continue;
                }
                let _ = fs::write(&counter, (seen + 1).to_string());
                if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("fired-{}.log", rule.group))) {
                    let _ = writeln!(log, "{line}");
                }
                match rule.when.as_str() {
                    "after" => after.push(rule),
                    "instead" => {
                        act(rule, &args, &wd, &dir, &real);
                        exit(0);
                    }
                    _ => act(rule, &args, &wd, &dir, &real),
                }
            }
        }
    }
    let status = Command::new(&real).args(&args).status();
    let code = status.ok().and_then(|s| s.code()).unwrap_or(1);
    if let Some(at) = subcommand(&args) {
        if args[at] == "worktree" && args[at + 1..].iter().any(|a| a == "add") {
            let _ = fs::write(dir.join("added"), "");
        }
    }
    if !after.is_empty() {
        let wd = workdir(&args);
        for rule in after {
            act(rule, &args, &wd, &dir, &real);
        }
    }
    exit(code);
}
"##;

/// A program that stands in for `git.exe` in a folder git must never be started from. It leaves
/// `git-was-run.txt` beside itself with the arguments it got.
#[cfg(windows)]
const PLANTED_SOURCE: &str = r##"
use std::io::Write;
fn main() {
    if let Ok(me) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(me.with_file_name("git-was-run.txt")) {
            let _ = writeln!(file, "{}", args.join(" "));
        }
    }
    std::process::exit(7);
}
"##;

const CHILD_FLAG: &str = "SHIPMENT_REPAIR_TEST_CHILD";
/// Assumption A1: milliseconds. Replaces the limits of every Git call that changes something
/// (claiming the branch, registering the worktree, filling it, running the project's hook).
const GIT_LIMIT_VAR: &str = "SHIPMENT_WORKTREE_GIT_TIMEOUT_MS";
/// Assumption A2: milliseconds. How long a create waits for another create in the same project.
const LOCK_WAIT_VAR: &str = "SHIPMENT_WORKTREE_LOCK_WAIT_MS";

fn is_child() -> bool {
    std::env::var_os(CHILD_FLAG).is_some()
}

fn real_git() -> PathBuf {
    let exe = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(exe))
        .find(|candidate| candidate.is_file())
        .expect("git must be installed to run these tests")
}

fn rustc() -> PathBuf {
    if let Some(rustc) = std::env::var_os("RUSTC") {
        return PathBuf::from(rustc);
    }
    if let Some(cargo) = std::env::var_os("CARGO") {
        let sibling =
            Path::new(&cargo).with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" });
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("rustc")
}

fn compile(source: &str) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!(
        "shipment-p3-rustc-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("program.rs");
    fs::write(&file, source).unwrap();
    let out = dir.join(if cfg!(windows) {
        "program.exe"
    } else {
        "program"
    });
    let built = Command::new(rustc())
        .args(["--edition", "2021", "-C", "opt-level=0"])
        .arg(&file)
        .arg("-o")
        .arg(&out)
        .output()
        .expect("rustc must be available to build the stand-in programs");
    assert!(
        built.status.success(),
        "could not build a stand-in program: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let bytes = fs::read(&out).unwrap();
    remove_tree(&dir);
    bytes
}

fn stand_in_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| compile(STAND_IN_SOURCE))
}

fn install_exe(dir: &Path, bytes: &[u8]) -> PathBuf {
    let target = dir.join(if cfg!(windows) { "git.exe" } else { "git" });
    fs::write(&target, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    }
    target
}

/// At most this many child processes run at once. Every Git call of a scenario goes through a
/// stand-in program first, and Shipment's own lookups give up after 5 seconds, so a machine that
/// runs all scenarios at once (and a build beside them) must not make a lookup late.
const MAX_CHILDREN: usize = 3;

struct ChildSlot;

impl ChildSlot {
    fn take() -> Self {
        let (running, free) = &CHILDREN;
        let mut running = running.lock().unwrap();
        while *running >= MAX_CHILDREN {
            running = free.wait(running).unwrap();
        }
        *running += 1;
        Self
    }
}

impl Drop for ChildSlot {
    fn drop(&mut self) {
        let (running, free) = &CHILDREN;
        *running.lock().unwrap() -= 1;
        free.notify_one();
    }
}

static CHILDREN: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// How a test runs itself again in a child process.
struct ChildSpec {
    name: &'static str,
    rules: Option<Vec<String>>,
    env: Vec<(&'static str, String)>,
    remove_env: Vec<&'static str>,
    cwd: Option<PathBuf>,
}

impl ChildSpec {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            rules: None,
            env: Vec::new(),
            remove_env: Vec::new(),
            cwd: None,
        }
    }

    /// The child's PATH starts with the stand-in git, armed with these rules by the scenario.
    fn stand_in(mut self, rules: Vec<String>) -> Self {
        self.rules = Some(rules);
        self
    }

    fn env(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.env.push((name, value.into()));
        self
    }

    fn remove_env(mut self, name: &'static str) -> Self {
        self.remove_env.push(name);
        self
    }

    #[cfg(windows)]
    fn cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self
    }
}

/// Runs the test named in `spec` again in a child process and returns once it has passed. The
/// child runs the real scenario. It is stopped and the test fails if it takes more than 4 minutes.
fn run_child(spec: ChildSpec) {
    let _slot = ChildSlot::take();
    isolate_git();
    let dir = std::env::temp_dir().join(format!(
        "shipment-p3-child-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", spec.name, "--nocapture", "--test-threads=1"])
        .env(CHILD_FLAG, "1");
    if let Some(rules) = &spec.rules {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        install_exe(&bin, stand_in_bytes());
        fs::write(dir.join("rules"), rules.join("\n")).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        command
            .env("PATH", path)
            .env("STAND_IN_DIR", &dir)
            .env("STAND_IN_REAL_GIT", real_git());
    }
    for (name, value) in &spec.env {
        command.env(name, value);
    }
    for name in &spec.remove_env {
        command.env_remove(name);
    }
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(fs::File::create(dir.join("child.out")).unwrap())
        .stderr(fs::File::create(dir.join("child.err")).unwrap());
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break Some(status),
            None if started.elapsed() > Duration::from_secs(240) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => thread::sleep(Duration::from_millis(100)),
        }
    };
    let text = format!(
        "{}\n{}",
        fs::read_to_string(dir.join("child.out")).unwrap_or_default(),
        fs::read_to_string(dir.join("child.err")).unwrap_or_default()
    );
    let _ = fs::write(dir.join("over"), "");
    remove_tree(&dir);
    assert!(
        status.is_some_and(|status| status.success()),
        "the scenario failed in the child process (status {status:?}):\n{text}"
    );
}

/// Child side: the stand-in git's folder, its switches and what it saw.
struct StandIn {
    dir: PathBuf,
}

impl StandIn {
    fn open() -> Self {
        Self {
            dir: PathBuf::from(
                std::env::var_os("STAND_IN_DIR").expect("this scenario runs in a child process"),
            ),
        }
    }

    /// Tells the stand-in where it may write and which project `$PROJECT` is.
    fn tell(&self, scratch: &Scratch, project: &Path) {
        fs::write(self.dir.join("scope"), plain(&scratch.base)).unwrap();
        fs::write(self.dir.join("project"), plain(project)).unwrap();
    }

    fn arm(&self) {
        fs::write(self.dir.join("armed"), "").unwrap();
    }

    fn disarm(&self) {
        let _ = fs::remove_file(self.dir.join("armed"));
    }

    fn fired(&self, group: &str) -> u32 {
        fs::read_to_string(self.dir.join(format!("fired-{group}")))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    fn fired_calls(&self, group: &str) -> Vec<String> {
        fs::read_to_string(self.dir.join(format!("fired-{group}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn hanging(&self, group: &str) -> bool {
        self.dir.join(format!("hanging-{group}")).exists()
    }

    /// The Git calls made, then the errors that creates ended with (for a message that explains a
    /// scenario that did not happen).
    fn calls(&self) -> String {
        format!(
            "{}\nerrors of the creates so far:\n{}",
            self.git_calls(),
            fs::read_to_string(self.dir.join("errors.log")).unwrap_or_default()
        )
    }

    fn git_calls(&self) -> String {
        fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
    }

    /// Forgets the calls made so far (the set-up of the scenario), so `calls` and `lc_all_calls`
    /// show only what the create made.
    fn forget_calls(&self) {
        let _ = fs::remove_file(self.dir.join("calls.log"));
        let _ = fs::remove_file(self.dir.join("lcall.log"));
    }

    /// Every call made since the start or since `forget_calls`: the value of LC_ALL it got
    /// (`<unset>` when it had none) and its arguments.
    fn lc_all_calls(&self) -> Vec<(String, String)> {
        fs::read_to_string(self.dir.join("lcall.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once('|'))
            .map(|(value, args)| (value.to_string(), args.to_string()))
            .collect()
    }
}

/// Runs `work` on its own thread and fails the test if it has not finished within `limit`.
fn within<T: Send + 'static>(
    limit: Duration,
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(limit) {
        Ok(value) => value,
        Err(_) => panic!("{what} did not finish within {limit:?}"),
    }
}

// --- Helpers for the second repair --------------------------------------------------------------

fn norm_text(text: &str) -> String {
    text.replace('\\', "/")
        .replace("//?/", "")
        .replace("/private/var/", "/var/")
        .replace("/private/tmp/", "/tmp/")
        .to_lowercase()
}

fn mentions_path(message: &str, path: &Path) -> bool {
    norm_text(message).contains(&norm_text(&path.to_string_lossy()))
}

/// The error must name the folder (as a whole path) and the branch it leaves in place.
fn assert_names_folder_and_branch(error: &str, folder: &Path, branch: &str) {
    assert!(
        mentions_path(error, folder),
        "the error does not name the folder {}: {error}",
        folder.display()
    );
    assert!(
        error.contains(branch),
        "the error does not name the branch {branch}: {error}"
    );
}

fn has_branch(project: &Path, branch: &str) -> bool {
    listed_branches(project).iter().any(|b| b == branch)
}

fn reflog_of(project: &Path, reference: &str) -> String {
    git(project, &["reflog", "show", "--format=%H %gs", reference])
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// A repository whose branch `branch` is the user's own, with a commit that no other branch has.
/// Returns the project and that commit.
fn repo_with_users_branch_named(scratch: &Scratch, branch: &str) -> (PathBuf, String) {
    let project = make_repo(scratch);
    git(&project, &["checkout", "-q", "-b", "scratch-side"]);
    fs::write(project.join("mine.txt"), "the user's own work\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "the user's commit"]);
    git(&project, &["branch", branch]);
    git(&project, &["checkout", "-q", "main"]);
    git(&project, &["branch", "-q", "-D", "scratch-side"]);
    let commit = git(&project, &["rev-parse", &format!("refs/heads/{branch}")]);
    (project, commit)
}

fn repo_with_users_branch(scratch: &Scratch) -> (PathBuf, String) {
    repo_with_users_branch_named(scratch, "shipment/fix-cart-total")
}

fn assert_users_branch_untouched(project: &Path, branch: &str, commit: &str) {
    let now = Command::new("git")
        .arg("-C")
        .arg(project)
        .args([
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .unwrap();
    assert!(
        now.status.success(),
        "the user's own branch {branch} was deleted"
    );
    assert_eq!(
        String::from_utf8_lossy(&now.stdout).trim(),
        commit,
        "the user's own branch {branch} moved to another commit"
    );
}

/// A project whose smudge filter `boom` (required) runs `command` for `attributed_path`.
fn project_with_filter(scratch: &Scratch, attributed_path: &str, command: &str) -> PathBuf {
    let project = make_repo(scratch);
    fs::write(
        project.join(".gitattributes"),
        format!("{attributed_path} filter=boom\n"),
    )
    .unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "attributes"]);
    git(&project, &["config", "filter.boom.smudge", command]);
    git(&project, &["config", "filter.boom.required", "true"]);
    project
}

/// A worktree that works: its folder, files, branch and record are all there and it is clean.
fn assert_working_worktree(
    project: &Path,
    made: &verre_proto::rpc::WorktreeCreateResult,
    what: &str,
) {
    let folder = Path::new(&made.path);
    assert!(
        folder.is_dir(),
        "{what}: the folder is not a folder: {}",
        made.path
    );
    assert!(
        folder.join("hello.txt").is_file() && folder.join("src").join("lib.txt").is_file(),
        "{what}: files of the commit are missing in {}",
        made.path
    );
    assert!(
        recorded_worktrees(project).contains(&canonical(folder)),
        "{what}: Git has no record of {}",
        made.path
    );
    assert_eq!(
        git(folder, &["rev-parse", "--abbrev-ref", "HEAD"]),
        made.branch,
        "{what}: the folder is not on its branch"
    );
    assert_eq!(
        git(folder, &["status", "--porcelain"]),
        "",
        "{what}: the new worktree is not clean"
    );
}

fn isolate_git() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    });
}

fn remove_tree(path: &Path) {
    for _ in 0..60 {
        clear_readonly(path);
        if fs::remove_dir_all(path).is_ok() || !path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

// --- Branch lookup that fails or hangs -----------------------------------------------------------
//
// Only the lookup of existing branches is refused: `show-ref`, its replacements `for-each-ref`
// and `branch --list/--format/--all`, and `rev-parse --branches`. Every other call goes to the
// real git, so the create gets past discovery, the branch name check and the head commit, and
// the test asserts that a refused call was really made.

fn lookup_rules(action: &str, times: u32) -> Vec<String> {
    [
        ("show-ref", ""),
        ("for-each-ref", ""),
        ("branch", "--list"),
        ("branch", "--format"),
        ("branch", "--all"),
        ("rev-parse", "--branches"),
    ]
    .iter()
    .map(|(sub, needle)| format!("lookup|{sub}|{needle}|instead|{action}|||{times}"))
    .collect()
}

fn lookup_scenario() {
    let scratch = Scratch::new();
    let (project, commit) = repo_with_users_branch(&scratch);
    let branch = "shipment/fix-cart-total";
    let reflog = reflog_of(&project, &format!("refs/heads/{branch}"));
    assert!(
        !reflog.is_empty(),
        "the user's branch has no reflog to compare"
    );
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);

    stand_in.arm();
    let started = Instant::now();
    let result = create(&project, "Fix cart total");
    let waited = started.elapsed();
    stand_in.disarm();

    assert!(
        !stand_in.fired_calls("lookup").is_empty(),
        "the create never made the branch lookup this test refuses (show-ref, for-each-ref, \
         branch --list/--format/--all or rev-parse --branches), so nothing was tested. Git calls \
         made:\n{}",
        stand_in.calls()
    );
    assert!(
        waited < Duration::from_secs(40),
        "the create took {waited:?}"
    );
    assert_users_branch_untouched(&project, branch, &commit);
    assert_eq!(reflog_of(&project, &format!("refs/heads/{branch}")), reflog);
    let error = result.expect_err("a create whose branch lookup failed must stop with an error");
    assert!(!error.to_string().trim().is_empty());
    assert_eq!(listed_branches(&project), vec![branch.to_string()]);
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
    assert!(
        !scratch.outer().exists(),
        "the shipment-worktrees folder was left behind"
    );
}

#[test]
fn s4a_repair2_branch_lookup_that_fails_once_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_child(
        ChildSpec::new("s4a_repair2_branch_lookup_that_fails_once_stops_and_keeps_existing_branch")
            .stand_in(lookup_rules("fail", 1)),
    );
}

#[test]
fn s4a_repair2_branch_lookup_that_hangs_once_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_child(
        ChildSpec::new("s4a_repair2_branch_lookup_that_hangs_once_stops_and_keeps_existing_branch")
            .stand_in(lookup_rules("hang", 1)),
    );
}

#[test]
fn s4a_repair2_branch_lookup_that_always_fails_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_repair2_branch_lookup_that_always_fails_stops_and_keeps_existing_branch",
        )
        .stand_in(lookup_rules("fail", u32::MAX)),
    );
}

#[test]
fn s4a_repair_moved_worktree_keeps_its_record_and_can_be_repaired() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    // The user made a worktree at the place a new task would use, then moved its folder.
    let old_place = scratch.worktrees().join("fix-cart-total");
    git(
        &project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/old",
            &plain(&old_place),
            "HEAD",
        ],
    );
    let moved = scratch.base.join("elsewhere").join("moved");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(&old_place, &moved).unwrap();
    assert!(!old_place.exists());

    let result = create(&project, "Fix cart total");

    // The create may succeed under another number or be refused; either way the moved
    // worktree keeps its record and its branch.
    if let Ok(made) = &result {
        assert!(
            !same_path(&made.path, &old_place),
            "the new worktree took the place of the moved one"
        );
        assert!(Path::new(&made.path).join("hello.txt").is_file());
    }
    assert!(
        git(&project, &["worktree", "list", "--porcelain"]).contains("refs/heads/feature/old"),
        "the record of the moved worktree was removed (create result: {:?})",
        result.as_ref().map(|m| &m.path).map_err(|e| e.to_string())
    );
    git(&project, &["worktree", "repair", &plain(&moved)]);
    assert!(
        recorded_worktrees(&project).contains(&canonical(&moved)),
        "git worktree repair did not bring the moved worktree back"
    );
    assert_eq!(
        git(&moved, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "feature/old"
    );
    assert!(moved.join("hello.txt").is_file());
}

#[test]
fn s4a_repair_submodule_refused_with_nothing_created() {
    let scratch = Scratch::new();
    let library = scratch.base.join("lib");
    fs::create_dir_all(&library).unwrap();
    git(&library, &["init", "-q", "-b", "main"]);
    fs::write(library.join("lib.txt"), "lib\n").unwrap();
    git(&library, &["add", "."]);
    git(&library, &["commit", "-q", "-m", "lib"]);
    let project = make_repo(&scratch);
    git(
        &project,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &plain(&library),
            "sub",
        ],
    );
    git(&project, &["commit", "-q", "-m", "add the submodule"]);
    let sub = project.join("sub");
    assert!(sub.join("lib.txt").is_file());
    let git_folder = git(&sub, &["rev-parse", "--absolute-git-dir"]);
    let before = sorted_names(Path::new(&git_folder).parent().unwrap());

    let error = create(&sub, "Fix cart total").expect_err("a submodule must be refused");

    assert!(!error.to_string().trim().is_empty());
    assert_eq!(
        sorted_names(Path::new(&git_folder).parent().unwrap()),
        before,
        "something was created inside the parent project's Git folder"
    );
    assert!(!scratch.outer().exists());
    assert!(!project.join("shipment-worktrees").exists());
    assert_eq!(listed_branches(&sub), Vec::<String>::new());
    assert_eq!(
        git(&sub, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn s4a_repair_project_with_separate_git_folder_refused_with_nothing_created() {
    let scratch = Scratch::new();
    let project = scratch.project();
    fs::create_dir_all(&project).unwrap();
    let git_folder = scratch.base.join("kept-elsewhere.git");
    git(
        &project,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--separate-git-dir={}", plain(&git_folder)),
        ],
    );
    fs::write(project.join("hello.txt"), "hello\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    let before = sorted_names(&scratch.base);

    let error = create(&project, "Fix cart total").expect_err("a separate Git folder is refused");

    assert!(!error.to_string().trim().is_empty());
    assert_eq!(
        sorted_names(&scratch.base),
        before,
        "a folder was created beside the project or its Git folder"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project).len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Second and third repair of M0-P3 (design-worktree-create-2 and -3): where anything could be in
// the folder, Shipment removes nothing, and says what it left. Every leftover is named in the
// error, or in the warning when the create goes on under the next number.
// ---------------------------------------------------------------------------------------------

// --- Filling the folder fails ---------------------------------------------------------------------

/// A required smudge filter that fails makes the plain `git worktree add` remove the folder and
/// its record by itself; the branch Shipment made is then Shipment's to remove. Everything is
/// gone and the error gives Git's own reason.
#[test]
fn s4a_ac4_failed_checkout_filter_leaves_nothing_and_gives_gits_reason() {
    let scratch = Scratch::new();
    let project = project_with_filter(&scratch, "hello.txt", "exit 1");

    let error = create(&project, "Fix cart total")
        .expect_err("a failing checkout is refused")
        .to_string();

    assert!(
        error.to_lowercase().contains("filter"),
        "the error does not give Git's reason (its message is about the failed filter): {error}"
    );
    assert_nothing_left(&scratch, &project);
}

// --- 3: somebody else registers a worktree at our folder -----------------------------------------

fn has_branch_anywhere(project: &Path, branch: &str) -> bool {
    !git(project, &["branch", "--list", branch]).is_empty()
}

fn foreign_scenario(instead_of_ours: bool) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("foreign"),
        1,
        "the create never ran `git worktree add`, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a folder that somebody else registered is not ours, so the create must stop")
        .to_string();
    assert!(
        recorded_worktrees(&project).contains(&canonical(&folder)),
        "their worktree record was removed: {error}"
    );
    for file in ["hello.txt", "theirs.txt"] {
        assert!(
            folder.join(file).is_file(),
            "their file {file} was deleted: {error}"
        );
    }
    assert!(
        folder.join("src").join("lib.txt").is_file(),
        "their file src/lib.txt was deleted: {error}"
    );
    assert_eq!(read_trimmed(&folder.join("theirs.txt")), "theirs");
    assert_eq!(
        git(&folder, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "theirs/branch",
        "their worktree was switched to another branch"
    );
    assert!(
        has_branch_anywhere(&project, "theirs/branch"),
        "their branch was deleted: {error}"
    );
    assert!(
        mentions_path(&error, &folder),
        "the error does not name the folder {}: {error}",
        folder.display()
    );
    if instead_of_ours {
        // Git said it worked but the record is not ours: Shipment removes nothing and names it.
        assert!(
            has_branch(&project, "shipment/fix-cart-total"),
            "the branch was removed although the record at our folder is not ours: {error}"
        );
    }
    if has_branch(&project, "shipment/fix-cart-total") {
        assert!(
            error.contains("shipment/fix-cart-total"),
            "the branch is left in place but the error does not name it: {error}"
        );
    }
}

#[test]
fn s4a_repair2_worktree_somebody_registers_at_our_folder_first_is_left_alone() {
    if is_child() {
        return foreign_scenario(false);
    }
    // Their `git worktree add` runs just before ours, so our own call finds the folder in use.
    run_child(
        ChildSpec::new("s4a_repair2_worktree_somebody_registers_at_our_folder_first_is_left_alone")
            .stand_in(vec![
                "foreign|worktree|add|before|foreign-add|theirs/branch||1".to_string(),
            ]),
    );
}

#[test]
fn s4a_repair2_worktree_registered_at_our_folder_instead_of_ours_is_left_alone() {
    if is_child() {
        return foreign_scenario(true);
    }
    // Their `git worktree add` runs instead of ours and the create is told that it worked: the
    // record at our path is on their branch, so the folder is not ours.
    run_child(
        ChildSpec::new(
            "s4a_repair2_worktree_registered_at_our_folder_instead_of_ours_is_left_alone",
        )
        .stand_in(vec![
            "foreign|worktree|add|instead|foreign-add|theirs/branch||1".to_string(),
        ]),
    );
}

// --- 4: a file with the name of one in the commit is already in the folder -----------------------

/// Another program puts hello.txt into our new empty folder before `git worktree add` runs. A
/// plain add refuses a folder that is not empty and leaves the file as it was.
fn planted_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("plant"),
        1,
        "the file was never planted, so nothing was tested (the create must run `git worktree \
         add <folder> <branch>`). Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a folder that already holds a file of the commit cannot be used")
        .to_string();
    assert_eq!(
        read_trimmed(&folder.join("hello.txt")),
        "mine",
        "the file that was in the folder before the add was overwritten or deleted: {error}"
    );
    assert!(
        mentions_path(&error, &folder),
        "the error does not name the folder {}: {error}",
        folder.display()
    );
    if has_branch(&project, "shipment/fix-cart-total") {
        assert!(
            error.contains("shipment/fix-cart-total"),
            "the branch is left in place but the error does not name it: {error}"
        );
    }
}

#[test]
fn s4a_repair2_same_named_file_planted_before_registering_is_not_deleted() {
    if is_child() {
        return planted_scenario();
    }
    run_child(
        ChildSpec::new("s4a_repair2_same_named_file_planted_before_registering_is_not_deleted")
            .stand_in(vec![
                "plant|worktree|add|before|write|$FOLDER/hello.txt|mine|1".to_string(),
            ]),
    );
}

// --- 5: the project's post-checkout hook ---------------------------------------------------------

/// Installs a post-checkout hook that logs the arguments it got and the folder it ran in (two
/// lines per run) and then runs `tail`.
fn install_post_checkout(project: &Path, log: &Path, tail: &str) {
    let hook = project.join(".git").join("hooks").join("post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let log = plain(log);
    fs::write(
        &hook,
        format!("#!/bin/sh\necho \"$@\" >> '{log}'\npwd >> '{log}'\n{tail}\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn hook_log(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .collect()
}

/// The hook ran once, in the new worktree, with `<null id> <commit> 1`.
fn assert_hook_ran_once_like_a_plain_add(log: &Path, commit: &str) {
    let lines = hook_log(log);
    assert_eq!(
        lines.len(),
        2,
        "the hook should have run exactly once (two log lines), got {lines:?}"
    );
    let expected = format!("{} {commit} 1", "0".repeat(commit.len()));
    assert_eq!(
        lines[0], expected,
        "the hook did not get the arguments a plain `git worktree add` gives"
    );
    assert!(
        lines[1].ends_with("/fix-cart-total"),
        "the hook did not run in the new worktree: {}",
        lines[1]
    );
}

#[test]
fn s4a_repair2_failing_post_checkout_hook_still_creates_the_worktree_with_a_warning() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let commit = git(&project, &["rev-parse", "HEAD"]);
    let log = scratch.base.join("hook.log");
    install_post_checkout(&project, &log, "exit 1");

    let made = create(&project, "Fix cart total")
        .expect("a failing project hook must not fail the create");

    let warning = made.warning.clone().unwrap_or_default();
    assert!(
        warning.to_lowercase().contains("post-checkout"),
        "the result carries no warning naming the hook: {:?}",
        made.warning
    );
    assert_hook_warning_is_honest(&warning);
    assert_working_worktree(&project, &made, "after a failing hook");
    assert_hook_ran_once_like_a_plain_add(&log, &commit);
}

#[test]
fn s4a_repair2_passing_post_checkout_hook_gets_plain_arguments_and_no_warning() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let commit = git(&project, &["rev-parse", "HEAD"]);
    let log = scratch.base.join("hook.log");
    install_post_checkout(&project, &log, "exit 0");
    // What a plain `git worktree add` gives this hook, for comparison.
    let plain_folder = scratch.base.join("plain-add");
    git(
        &project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "plain-add",
            &plain(&plain_folder),
            "HEAD",
        ],
    );
    let plain_run = hook_log(&log);
    assert_eq!(
        plain_run.len(),
        2,
        "the plain add did not run the hook once"
    );
    fs::remove_file(&log).unwrap();

    let made = create(&project, "Fix cart total").expect("create must succeed");

    assert_eq!(made.warning, None, "a passing hook must not give a warning");
    assert_working_worktree(&project, &made, "after a passing hook");
    assert_hook_ran_once_like_a_plain_add(&log, &commit);
    assert_eq!(
        hook_log(&log)[0],
        plain_run[0],
        "the hook got other arguments than from a plain `git worktree add`"
    );
}

#[test]
fn s4a_repair2_project_without_a_hook_creates_without_a_warning() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    let made = create(&project, "Fix cart total").expect("create must succeed");

    assert_eq!(made.warning, None, "no hook, so no warning");
    assert_working_worktree(&project, &made, "without a hook");
}

fn hook_that_never_ends_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    install_post_checkout(&project, &log, "sleep 30\nexit 1");
    let started = Instant::now();
    let result = within(
        Duration::from_secs(60),
        "a create whose project hook never ends",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();

    assert!(
        waited < Duration::from_secs(25),
        "the create waited {waited:?} for a hook that takes 30 s, with the limit at \
         {HANG_LIMIT_MS} ms (assumption A1: {GIT_LIMIT_VAR})"
    );
    let made = result.expect("a project hook that never ends must not fail the create");
    let warning = made.warning.clone().unwrap_or_default();
    assert!(
        warning.to_lowercase().contains("post-checkout"),
        "the result carries no warning naming the hook: {:?}",
        made.warning
    );
    assert_hook_warning_is_honest(&warning);
    assert_eq!(hook_log(&log).len(), 2, "the hook did not run exactly once");
    for file in ["hello.txt", "src/lib.txt"] {
        assert!(
            Path::new(&made.path).join(file).is_file(),
            "{file} is missing in the new worktree"
        );
    }
    // The hook's shell may still be sleeping in the folder; the scratch area waits for it.
}

#[test]
fn s4a_repair2_post_checkout_hook_that_never_ends_gives_a_warning_in_bounded_time() {
    if is_child() {
        return hook_that_never_ends_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_repair2_post_checkout_hook_that_never_ends_gives_a_warning_in_bounded_time",
        )
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

// --- 7: a branch of the user that differs only in letter case -------------------------------------

fn case_scenario(pack: bool) {
    let scratch = Scratch::new();
    let users = "shipment/Fix-Cart-Total";
    let (project, commit) = repo_with_users_branch_named(&scratch, users);
    if pack {
        git(&project, &["pack-refs", "--all"]);
    }
    let reflog = reflog_of(&project, &format!("refs/heads/{users}"));
    assert!(
        !reflog.is_empty(),
        "the user's branch has no reflog to compare"
    );
    let before = listed_branches(&project);

    let made = create(&project, "Fix cart total").expect("create must succeed");

    assert_ne!(
        made.branch.to_lowercase(),
        "shipment/fix-cart-total",
        "the new branch {} differs from the user's branch {users} only in letter case",
        made.branch
    );
    let tail = Path::new(&made.path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    assert_ne!(
        tail, "fix-cart-total",
        "the new folder reuses the user's name"
    );
    assert_working_worktree(
        &project,
        &made,
        "next to a user branch that differs in case",
    );
    assert_users_branch_untouched(&project, users, &commit);
    assert_eq!(
        reflog_of(&project, &format!("refs/heads/{users}")),
        reflog,
        "the reflog of the user's branch changed"
    );
    let mut expected = before;
    expected.push(made.branch.clone());
    expected.sort();
    let mut now = listed_branches(&project);
    now.sort();
    assert_eq!(now, expected, "branches other than the new one changed");
}

#[test]
fn s4a_repair2_users_branch_that_differs_only_in_case_is_never_reused_or_touched() {
    case_scenario(false);
}

#[test]
fn s4a_repair2_users_packed_branch_that_differs_only_in_case_is_never_reused_or_touched() {
    case_scenario(true);
}

// --- 8: names that are a problem on Windows, and a branch called `shipment` ----------------------

fn reserved_windows_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

#[test]
fn s4a_repair2_device_name_titles_get_a_working_worktree_or_a_clear_reason() {
    for title in ["nul", "aux", "con", "NUL", "Com1", "prn", "lpt1"] {
        let scratch = Scratch::new();
        let project = make_repo(&scratch);
        match create(&project, title) {
            Ok(made) => {
                assert_working_worktree(&project, &made, title);
                if cfg!(windows) {
                    let name = Path::new(&made.path)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    assert!(
                        !reserved_windows_name(&name),
                        "title {title:?} got the folder {name}, which Windows reads as a device"
                    );
                }
            }
            Err(error) => {
                let message = error.to_string().to_lowercase();
                assert!(
                    message.contains(&title.to_lowercase())
                        && [
                            "reserved",
                            "windows",
                            "device",
                            "not allowed",
                            "cannot be used"
                        ]
                        .iter()
                        .any(|word| message.contains(word)),
                    "title {title:?} was refused without a clear reason (it must name the \
                     title and say it is reserved or not allowed): {error}"
                );
                assert_nothing_left(&scratch, &project);
            }
        }
    }
}

#[test]
fn s4a_repair2_users_branch_called_shipment_gets_a_working_name_or_a_clear_reason() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    git(&project, &["branch", "shipment"]);
    let commit = git(&project, &["rev-parse", "refs/heads/shipment"]);

    match create(&project, "Fix cart total") {
        Ok(made) => assert_working_worktree(&project, &made, "next to a branch called shipment"),
        Err(error) => {
            let message = error
                .to_string()
                .to_lowercase()
                .replace(['\'', '"', '`'], "");
            assert!(
                [
                    "branch shipment",
                    "branch named shipment",
                    "branch called shipment"
                ]
                .iter()
                .any(|phrase| message.contains(phrase)),
                "the refusal does not say that the existing branch called shipment is the \
                 reason: {error}"
            );
            let left: Vec<String> = listed_branches(&project)
                .into_iter()
                .filter(|branch| branch != "shipment")
                .collect();
            assert_eq!(left, Vec::<String>::new(), "a branch was left behind");
            assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
            assert!(!scratch.outer().exists());
        }
    }
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/shipment"]),
        commit,
        "the user's branch called shipment changed"
    );
}

// --- 9 and 10: a git that never answers ----------------------------------------------------------

/// A create bounded by A1 (6 s: ordinary Git steps share that limit, so a slow machine still has
/// room), then the next create in the same project must work.
fn never_answers_scenario(registering: bool) {
    let scratch = Scratch::new();
    let project = if registering {
        make_repo(&scratch)
    } else {
        project_with_filter(&scratch, "hello.txt", "sleep 30; cat")
    };
    let stand_in = registering.then(StandIn::open);
    if let Some(stand_in) = &stand_in {
        stand_in.tell(&scratch, &project);
        stand_in.arm();
    }
    let folder = scratch.worktrees().join("fix-cart-total");

    let started = Instant::now();
    let result = within(
        Duration::from_secs(60),
        "a create whose git never answers",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();

    if let Some(stand_in) = &stand_in {
        stand_in.disarm();
        assert!(
            stand_in.hanging("reg"),
            "git never hung while registering, so nothing was tested. Git calls made:\n{}",
            stand_in.calls()
        );
    }
    assert!(
        waited < Duration::from_secs(25),
        "the create took {waited:?} with the limit at {HANG_LIMIT_MS} ms (assumption A1: \
         {GIT_LIMIT_VAR})"
    );
    let error = result
        .expect_err("a git that never answers must end the create with an error")
        .to_string();
    // Rule A1: the error says Git took too long and whether it was stopped; while filling there is
    // a record and no index, and that is no reason to say that Git "stopped".
    assert_took_too_long_wording(&error);
    // Nothing is deleted after a timeout, and the error says what is left.
    assert!(folder.is_dir(), "the folder was removed: {error}");
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch was removed: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, "shipment/fix-cart-total");
    if !registering {
        assert!(
            recorded_worktrees(&project).contains(&canonical(&folder)),
            "the worktree record was removed: {error}"
        );
        assert!(
            error.to_lowercase().contains("record"),
            "the error does not name the worktree record that is left: {error}"
        );
        git(&project, &["config", "--unset", "filter.boom.smudge"]);
        git(&project, &["config", "--unset", "filter.boom.required"]);
    }

    // The next create in this project still works, and does not take the leftovers' names.
    let next = create(&project, "Fix cart total")
        .expect("the next create in the project must still work after a timeout");
    assert_ne!(next.branch, "shipment/fix-cart-total");
    assert_working_worktree(&project, &next, "the create after a timeout");
    assert!(
        folder.is_dir(),
        "the leftover folder was removed by the next create"
    );
}

#[test]
fn s4a_repair2_git_that_never_answers_while_registering_ends_in_bounded_time_and_deletes_nothing() {
    if is_child() {
        return never_answers_scenario(true);
    }
    run_child(
        ChildSpec::new(
            "s4a_repair2_git_that_never_answers_while_registering_ends_in_bounded_time_and_deletes_nothing",
        )
        .stand_in(vec!["reg|worktree|add|instead|hang|||1".to_string()])
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

#[test]
fn s4a_repair2_git_that_never_answers_while_filling_ends_in_bounded_time_and_deletes_nothing() {
    if is_child() {
        return never_answers_scenario(false);
    }
    // The smudge filter of hello.txt sleeps for 30 seconds, so the add outlasts the limit. Git
    // leaves the record (and no index file) behind when it is stopped.
    run_child(
        ChildSpec::new(
            "s4a_repair2_git_that_never_answers_while_filling_ends_in_bounded_time_and_deletes_nothing",
        )
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

fn waiting_create_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    stand_in.arm();
    let first = thread::spawn({
        let project = project.clone();
        move || create(&project, "Fix cart total")
    });
    let waiting_since = Instant::now();
    while !stand_in.hanging("reg") {
        assert!(
            waiting_since.elapsed() < Duration::from_secs(20) && !first.is_finished(),
            "the first create never got stuck registering. Git calls made:\n{}",
            stand_in.calls()
        );
        thread::sleep(Duration::from_millis(50));
    }

    let started = Instant::now();
    let second = within(
        Duration::from_secs(20),
        "a second create that waits for a stuck first one",
        {
            let project = project.clone();
            move || create(&project, "Another task")
        },
    );
    let waited = started.elapsed();
    let first_was_still_stuck = !first.is_finished();

    assert!(
        waited < Duration::from_secs(5),
        "the second create waited {waited:?} (assumption A2: {LOCK_WAIT_VAR})"
    );
    assert!(
        first_was_still_stuck,
        "the first create had already ended, so the wait was not tested"
    );
    let error = second
        .expect_err("a create that waits too long for another one must give up")
        .to_string();
    assert!(
        error
            .to_lowercase()
            .contains("another worktree is being created"),
        "the message is not plain: {error}"
    );
    assert!(
        !has_branch(&project, "shipment/another-task")
            && !scratch.worktrees().join("another-task").exists(),
        "the second create left something behind"
    );

    let first_result = first.join().unwrap();
    stand_in.disarm();
    assert!(
        first_result.is_err(),
        "the stuck first create should end with an error"
    );
}

#[test]
fn s4a_repair2_second_create_that_waits_for_a_stuck_first_gets_a_plain_message_in_bounded_time() {
    if is_child() {
        return waiting_create_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_repair2_second_create_that_waits_for_a_stuck_first_gets_a_plain_message_in_bounded_time",
        )
        .stand_in(vec!["reg|worktree|add|instead|hang|||1".to_string()])
        .env(GIT_LIMIT_VAR, "12000")
        .env(LOCK_WAIT_VAR, "500"),
    );
}

// --- 11: Windows starts programs from the current folder first ------------------------------------

#[cfg(windows)]
fn planted_git_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    // The process's own folder holds a git.exe (the parent put it there); so does the project.
    let in_current_folder = std::env::current_dir().unwrap();
    assert!(
        in_current_folder.join("git.exe").is_file(),
        "the planted git.exe is missing from the current folder"
    );
    fs::copy(in_current_folder.join("git.exe"), project.join("git.exe")).unwrap();

    let result = create(&project, "Fix cart total");

    for marker in [
        in_current_folder.join("git-was-run.txt"),
        project.join("git-was-run.txt"),
    ] {
        assert!(
            !marker.exists(),
            "a git.exe from the current folder or the project was run with: {}",
            fs::read_to_string(&marker).unwrap_or_default()
        );
    }
    let made = result.expect("the real git on PATH must be used");
    assert_working_worktree(&project, &made, "with a planted git.exe around");
}

#[cfg(windows)]
#[test]
fn s4a_repair2_git_exe_planted_in_the_current_folder_is_never_run() {
    if is_child() {
        return planted_git_scenario();
    }
    isolate_git();
    let work = std::env::temp_dir().join(format!(
        "shipment-p3-planted-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("git.exe"), compile(PLANTED_SOURCE)).unwrap();

    // With this variable present Windows keeps its old rule of looking in the current folder
    // first; the child must not have it.
    let outcome = std::panic::catch_unwind(|| {
        run_child(
            ChildSpec::new("s4a_repair2_git_exe_planted_in_the_current_folder_is_never_run")
                .remove_env("NoDefaultCurrentDirectoryInExePath")
                .cwd(work.clone()),
        )
    });
    let ran = fs::read_to_string(work.join("git-was-run.txt")).unwrap_or_default();
    remove_tree(&work);
    assert!(
        ran.is_empty(),
        "the git.exe planted in the current folder was run with: {ran}"
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

// --- 12: refusals say the true reason -------------------------------------------------------------

#[test]
fn s4a_repair2_submodule_refusal_says_it_is_a_submodule() {
    let scratch = Scratch::new();
    let library = scratch.base.join("lib");
    fs::create_dir_all(&library).unwrap();
    git(&library, &["init", "-q", "-b", "main"]);
    fs::write(library.join("lib.txt"), "lib\n").unwrap();
    git(&library, &["add", "."]);
    git(&library, &["commit", "-q", "-m", "lib"]);
    let project = make_repo(&scratch);
    git(
        &project,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &plain(&library),
            "sub",
        ],
    );
    git(&project, &["commit", "-q", "-m", "add the submodule"]);

    let error = create(&project.join("sub"), "Fix cart total")
        .expect_err("a submodule must be refused")
        .to_string()
        .to_lowercase();

    assert!(
        error.contains("submodule"),
        "the refusal does not say that the project is a submodule: {error}"
    );
}

#[test]
fn s4a_repair2_separate_git_folder_refusal_says_where_the_git_folder_is() {
    let scratch = Scratch::new();
    let project = scratch.project();
    fs::create_dir_all(&project).unwrap();
    let git_folder = scratch.base.join("kept-elsewhere.git");
    git(
        &project,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--separate-git-dir={}", plain(&git_folder)),
        ],
    );
    fs::write(project.join("hello.txt"), "hello\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);

    let error = create(&project, "Fix cart total")
        .expect_err("a separate Git folder is refused")
        .to_string()
        .to_lowercase();

    assert!(
        error.contains("git folder"),
        "the refusal does not talk about the Git folder: {error}"
    );
    assert!(
        !error.contains("submodule"),
        "the refusal blames a submodule, which this project is not: {error}"
    );
}

/// Makes `dir` refuse new files and folders for its owner. Dropping it restores the folder.
struct Locked(PathBuf);

fn lock_folder(dir: &Path) -> Option<Locked> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(dir).ok()?.permissions();
        permissions.set_mode(0o555);
        fs::set_permissions(dir, permissions).ok()?;
    }
    #[cfg(windows)]
    {
        let shown = dir.to_string_lossy().into_owned();
        let denied = Command::new("icacls")
            .arg(shown.trim_start_matches(r"\\?\"))
            .args(["/deny", "*S-1-1-0:(AD,WD)"])
            .output()
            .ok()?;
        if !denied.status.success() {
            return None;
        }
    }
    let locked = Locked(dir.to_path_buf());
    let probe = dir.join("probe-folder");
    if fs::create_dir(&probe).is_ok() {
        let _ = fs::remove_dir(&probe);
        return None;
    }
    Some(locked)
}

impl Drop for Locked {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
        #[cfg(windows)]
        {
            let shown = self.0.to_string_lossy().into_owned();
            let _ = Command::new("icacls")
                .arg(shown.trim_start_matches(r"\\?\"))
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
    }
}

#[test]
fn s4a_repair2_parent_folder_without_write_permission_is_refused_naming_the_path() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let Some(locked) = lock_folder(&scratch.base) else {
        eprintln!("SKIPPED: this system does not stop its owner from writing into a folder");
        return;
    };

    let result = create(&project, "Fix cart total");
    drop(locked);

    let error = result
        .expect_err("a project whose parent folder cannot be written to is refused")
        .to_string();
    assert!(
        mentions_path(&error, &scratch.outer()),
        "the error does not name the folder that could not be made, {}: {error}",
        scratch.outer().display()
    );
    let lower = error.to_lowercase();
    assert!(
        lower.contains("permission") || lower.contains("write"),
        "the error does not say that writing is not allowed: {error}"
    );
    assert_nothing_left(&scratch, &project);
}

// ---------------------------------------------------------------------------------------------
// Third repair of M0-P3 (design-worktree-create-3): one plain `git worktree add`, outcome read
// from Git's record.
// ---------------------------------------------------------------------------------------------

/// True when `text` names `branch` itself, not only a longer name that starts with it.
fn names_branch(text: &str, branch: &str) -> bool {
    text.match_indices(branch).any(|(at, _)| {
        !text[at + branch.len()..]
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || matches!(next, '-' | '_' | '/' | '.'))
    })
}

// --- Parity with a plain `git worktree add` -------------------------------------------------------
//
// The same project is built twice, in two scratch areas. A plain `git worktree add <folder>
// <branch>` runs in one copy (after the same branch and empty folder Shipment makes) and the
// create runs in the other. The new folder's files, `git status` and everything the project's
// post-checkout hook saw must be the same.

const PARITY_HOOK: &str = r##"#!/bin/sh
{
echo "ARGS: $*"
echo "PWD: $(pwd)"
echo "TOP: $(git rev-parse --show-toplevel)"
env | grep -E '^(GIT_|LC_|LANG)' | sort
echo "TXT: $(git ls-files '*.txt' | tr '\n' ' ')"
echo "END"
} >> 'LOG'
"##;

fn write_parity_hook(hook: &Path, log: &Path) {
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(hook, PARITY_HOOK.replace("LOG", &plain(log))).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn parity_project(kind: &str, scratch: &Scratch, log: &Path) -> PathBuf {
    match kind {
        "submodules" => {
            let library = scratch.base.join("lib");
            fs::create_dir_all(&library).unwrap();
            git(&library, &["init", "-q", "-b", "main"]);
            fs::write(library.join("lib.txt"), "lib\n").unwrap();
            git(&library, &["add", "."]);
            git(&library, &["commit", "-q", "-m", "lib"]);
            let project = make_repo(scratch);
            git(&project, &["config", "protocol.file.allow", "always"]);
            git(
                &project,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    &plain(&library),
                    "sub",
                ],
            );
            git(&project, &["commit", "-q", "-m", "add the submodule"]);
            git(&project, &["config", "submodule.recurse", "true"]);
            write_parity_hook(
                &project.join(".git").join("hooks").join("post-checkout"),
                log,
            );
            project
        }
        "ignored-hooks-folder" => {
            let project = make_repo(scratch);
            // A husky-style hooks folder: relative `core.hooksPath`, and the folder (hook
            // included) is ignored, so the new worktree does not have it.
            fs::create_dir_all(project.join(".husky").join("_")).unwrap();
            fs::write(project.join(".husky").join("_").join(".gitignore"), "*\n").unwrap();
            write_parity_hook(&project.join(".husky").join("_").join("post-checkout"), log);
            git(&project, &["config", "core.hooksPath", ".husky/_"]);
            assert_eq!(
                git(&project, &["status", "--porcelain"]),
                "",
                "the hooks folder is not ignored, so the scenario is not the one intended"
            );
            project
        }
        "sparse" => {
            let project = make_repo(scratch);
            fs::create_dir_all(project.join("other")).unwrap();
            fs::write(project.join("other").join("o.txt"), "other\n").unwrap();
            git(&project, &["add", "."]);
            git(&project, &["commit", "-q", "-m", "other"]);
            git(&project, &["sparse-checkout", "set", "src"]);
            write_parity_hook(
                &project.join(".git").join("hooks").join("post-checkout"),
                log,
            );
            project
        }
        _ => unreachable!(),
    }
}

/// Every file and folder of a worktree (not Git's own `.git` entries) with the file contents,
/// the scratch area `base` shown as `<base>`.
fn tree_snapshot(root: &Path, base: &Path) -> Vec<String> {
    fn walk(root: &Path, base: &str, dir: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = plain(path.strip_prefix(root).unwrap());
            if entry.file_name() == ".git" {
                out.push(format!("{relative} (present)"));
            } else if path.is_dir() {
                out.push(format!("{relative}/"));
                walk(root, base, &path, out);
            } else {
                let content = fs::read_to_string(&path).unwrap_or_default();
                out.push(format!(
                    "{relative}={}",
                    content.trim().replace(base, "<base>")
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &plain(base), root, &mut out);
    out
}

/// A hook log with the scratch area and the commit replaced, so two runs can be compared.
fn comparable_log(log: &Path, scratch: &Scratch, commit: &str) -> Vec<String> {
    let base = norm_text(&plain(&scratch.base));
    let msys = if base.as_bytes().get(1..3) == Some(b":/") {
        format!("/{}{}", &base[0..1], &base[2..])
    } else {
        base.clone()
    };
    // A shell may show the scratch folder as /tmp/<name>; only the name is left to replace.
    let name = norm_text(&scratch.base.file_name().unwrap().to_string_lossy());
    norm_text(&fs::read_to_string(log).unwrap_or_default())
        .replace(&base, "<base>")
        .replace(&msys, "<base>")
        .replace(&name, "<scratch>")
        .replace(&commit.to_lowercase(), "<commit>")
        .lines()
        .map(|line| line.trim().to_string())
        .collect()
}

fn parity_scenario(kind: &str) {
    let ours = Scratch::new();
    let our_log = ours.base.join("hook.log");
    let project = parity_project(kind, &ours, &our_log);
    let our_commit = git(&project, &["rev-parse", "HEAD"]);

    let theirs = Scratch::new();
    let their_log = theirs.base.join("hook.log");
    let copy = parity_project(kind, &theirs, &their_log);
    let their_commit = git(&copy, &["rev-parse", "HEAD"]);
    let branch = "shipment/fix-cart-total";
    git(&copy, &["branch", branch, &their_commit]);
    let plain_folder = theirs.worktrees().join("fix-cart-total");
    fs::create_dir_all(&plain_folder).unwrap();
    let plain_add = Command::new("git")
        .arg("-C")
        .arg(&copy)
        .args(["worktree", "add"])
        .arg(plain(&plain_folder))
        .arg(branch)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        plain_add.status.success(),
        "the plain git worktree add failed, so there is nothing to compare with: {}",
        String::from_utf8_lossy(&plain_add.stderr)
    );

    let made = create(&project, "Fix cart total")
        .expect("a project a plain `git worktree add` can handle must get its worktree");

    assert_eq!(
        made.warning, None,
        "a plain add ran the hook without a problem, so there is nothing to warn about"
    );
    let folder = PathBuf::from(&made.path);
    assert_eq!(
        tree_snapshot(&folder, &ours.base),
        tree_snapshot(&plain_folder, &theirs.base),
        "the files in the new worktree differ from what a plain `git worktree add` gives"
    );
    assert_eq!(
        git(&folder, &["status", "--porcelain"]),
        git(&plain_folder, &["status", "--porcelain"]),
        "`git status` in the new worktree differs from the one after a plain add"
    );
    assert_eq!(
        git(&folder, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch,
        "the new worktree is not on its branch"
    );
    let theirs_seen = comparable_log(&their_log, &theirs, &their_commit);
    assert!(
        theirs_seen.iter().any(|line| line == "end"),
        "the hook did not run in the plain add, so the scenario is not the one intended: \
         {theirs_seen:?}"
    );
    let ours_seen = comparable_log(&our_log, &ours, &our_commit);
    assert_eq!(
        ours_seen, theirs_seen,
        "the hook saw something else than in a plain `git worktree add` (arguments, folder, \
         GIT_* variables or `git ls-files '*.txt'`)"
    );
}

#[test]
fn s4a_repair3_project_with_submodules_and_recurse_on_is_filled_like_a_plain_add() {
    parity_scenario("submodules");
}

#[test]
fn s4a_repair3_ignored_relative_hooks_folder_runs_its_hook_like_a_plain_add() {
    parity_scenario("ignored-hooks-folder");
}

#[test]
fn s4a_repair3_sparse_checkout_project_is_filled_like_a_plain_add() {
    parity_scenario("sparse");
}

// --- Somebody else makes our folder after our branch is claimed --------------------------------------

const BRANCH_LOCK: &str = "$PROJECT/.git/refs/heads/shipment/fix-cart-total.lock";

/// The stand-in makes `$WORKTREES/fix-cart-total` (and, when asked, a file in it, and a
/// lock that stops the branch from being deleted) right after the branch is claimed.
fn stranger_folder_scenario(with_file: bool, branch_cannot_be_deleted: bool) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let theirs = scratch.worktrees().join("fix-cart-total");

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("stranger"),
        1,
        "the folder was never made after the claim, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let made = result.expect(
        "a folder somebody else made is not ours: the next number is free and must be used",
    );
    assert!(
        theirs.is_dir(),
        "their folder was removed (it was {})",
        if with_file { "not empty" } else { "empty" }
    );
    if with_file {
        assert_eq!(
            read_trimmed(&theirs.join("theirs.txt")),
            "theirs",
            "their file was changed or deleted"
        );
    } else {
        assert_eq!(
            sorted_names(&theirs),
            Vec::<String>::new(),
            "their empty folder was filled or changed"
        );
    }
    assert!(
        !recorded_worktrees(&project).contains(&canonical(&theirs)),
        "their folder was given a worktree record"
    );
    assert_eq!(made.branch, "shipment/fix-cart-total-2");
    assert_eq!(
        Path::new(&made.path).file_name().unwrap(),
        "fix-cart-total-2",
        "the create did not go on under the next number"
    );
    assert_working_worktree(&project, &made, "under the next number");
    let warning = made.warning.clone().unwrap_or_default();
    if branch_cannot_be_deleted {
        assert_eq!(
            stand_in.fired("lock"),
            1,
            "the branch was never locked, so nothing was tested"
        );
        assert!(
            has_branch(&project, "shipment/fix-cart-total"),
            "the branch could not have been deleted, yet it is gone"
        );
    }
    if has_branch(&project, "shipment/fix-cart-total") {
        assert!(
            names_branch(&warning, "shipment/fix-cart-total"),
            "the branch of the abandoned try is left in place but the warning does not name it: \
             {:?}",
            made.warning
        );
    }
}

#[test]
fn s4a_repair3_empty_folder_somebody_made_after_the_claim_stays_and_the_next_number_is_used() {
    if is_child() {
        return stranger_folder_scenario(false, false);
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_empty_folder_somebody_made_after_the_claim_stays_and_the_next_number_is_used",
        )
        .stand_in(vec![
            "stranger|branch|shipment/fix-cart-total|after|mkdir|$WORKTREES/fix-cart-total||1"
                .to_string(),
        ]),
    );
}

#[test]
fn s4a_repair3_folder_with_a_file_somebody_made_after_the_claim_stays_and_the_next_number_is_used()
{
    if is_child() {
        return stranger_folder_scenario(true, false);
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_folder_with_a_file_somebody_made_after_the_claim_stays_and_the_next_number_is_used",
        )
        .stand_in(vec![
            "stranger|branch|shipment/fix-cart-total|after|mkdir|$WORKTREES/fix-cart-total||1"
                .to_string(),
            "file|branch|shipment/fix-cart-total|after|write|$WORKTREES/fix-cart-total/theirs.txt|theirs|1"
                .to_string(),
        ]),
    );
}

#[test]
fn s4a_repair3_branch_that_cannot_be_deleted_during_undo_is_named_in_the_warning() {
    if is_child() {
        return stranger_folder_scenario(false, true);
    }
    // A `.lock` file beside the branch's reference makes every attempt to delete it fail, however
    // Shipment deletes it.
    run_child(
        ChildSpec::new(
            "s4a_repair3_branch_that_cannot_be_deleted_during_undo_is_named_in_the_warning",
        )
        .stand_in(vec![
            "stranger|branch|shipment/fix-cart-total|after|mkdir|$WORKTREES/fix-cart-total||1"
                .to_string(),
            format!("lock|branch|shipment/fix-cart-total|after|write|{BRANCH_LOCK}|locked|1"),
        ]),
    );
}

// --- Our branch is checked out somewhere else before our add -------------------------------------

fn checked_out_elsewhere_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");
    let theirs = scratch.base.join("proj-elsewhere");
    let branch = "shipment/fix-cart-total";

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("else"),
        1,
        "the branch was never checked out elsewhere, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a branch that is checked out in another worktree cannot be used")
        .to_string();
    assert!(
        recorded_worktrees(&project).contains(&canonical(&theirs)),
        "their worktree record was removed: {error}"
    );
    assert!(
        theirs.join("hello.txt").is_file(),
        "their worktree lost its files: {error}"
    );
    assert!(
        has_branch(&project, branch),
        "their branch was deleted while their worktree uses it: {error}"
    );
    assert_eq!(
        git(&theirs, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch,
        "their worktree was switched to another branch"
    );
    assert!(
        names_branch(&error, branch),
        "the error does not name the branch {branch}: {error}"
    );
    assert!(
        !folder.exists(),
        "our own empty folder was not removed: {error}"
    );
}

#[test]
fn s4a_repair3_branch_checked_out_elsewhere_keeps_their_worktree_and_branch_and_names_the_branch() {
    if is_child() {
        return checked_out_elsewhere_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_branch_checked_out_elsewhere_keeps_their_worktree_and_branch_and_names_the_branch",
        )
        .stand_in(vec![
            "else|worktree|add|before|elsewhere|$PROJECT-elsewhere|$BRANCH|1".to_string(),
        ]),
    );
}

// --- Git cannot be started after the claim -------------------------------------------------------
//
// The stand-in git renames itself once the branch is claimed, so the path the create found at the
// start does not lead to a program any more. (A unit test next to the code can do the same with a
// path that never existed; this one needs no hook in the product.)

fn git_vanishes_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");
    let branch = "shipment/fix-cart-total";

    stand_in.arm();
    let result = within(
        Duration::from_secs(30),
        "a create whose git cannot be started",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("gone"),
        1,
        "git was never made unstartable, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a git that cannot be started ends the create with an error")
        .to_string();
    assert!(
        has_branch(&project, branch),
        "the branch is gone although git could not be started to remove it: {error}"
    );
    assert!(
        names_branch(&error, branch),
        "the error does not name the branch {branch} that is left: {error}"
    );
    if folder.exists() {
        assert!(
            mentions_path(&error, &folder),
            "the folder {} is left but the error does not name it: {error}",
            folder.display()
        );
    }
    assert_eq!(
        recorded_worktrees(&project),
        vec![canonical(&project)],
        "a worktree record appeared although git was never run"
    );
}

#[test]
fn s4a_repair3_git_that_cannot_be_started_after_the_claim_names_the_folder_and_the_branch() {
    if is_child() {
        return git_vanishes_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_git_that_cannot_be_started_after_the_claim_names_the_folder_and_the_branch",
        )
        .stand_in(vec![
            "gone|branch|shipment/fix-cart-total|after|vanish|||1".to_string(),
        ])
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

// --- The record lookup after the add fails or hangs ----------------------------------------------

fn record_lookup_scenario(hang: bool) {
    let group = if hang { "late-hang" } else { "late-fail" };
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");

    stand_in.arm();
    let started = Instant::now();
    let result = within(
        Duration::from_secs(60),
        "a create whose lookup after the add fails",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();
    stand_in.disarm();

    assert!(
        stand_in.fired(group) >= 1,
        "no git call was made after the add, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    if hang {
        assert!(stand_in.hanging(group), "no git call hung after the add");
        assert!(
            waited < Duration::from_secs(30),
            "the create waited {waited:?} for a lookup that never answers"
        );
    }
    let error = result
        .expect_err("a lookup that fails after the add cannot confirm the worktree")
        .to_string();
    let lower = error.to_lowercase();
    assert!(
        lower.contains("did not answer"),
        "the error does not say that Git did not answer: {error}"
    );
    assert!(
        !lower.contains("no record"),
        "the error says there is no record, but Git was never asked successfully: {error}"
    );
    assert!(
        lower.contains("record"),
        "the error does not name the worktree record that may exist: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, "shipment/fix-cart-total");
    // Nothing is removed: the add had finished, so the folder is filled and recorded.
    assert!(
        folder.join("hello.txt").is_file() && folder.join("src").join("lib.txt").is_file(),
        "the worktree's files were removed: {error}"
    );
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch was removed: {error}"
    );
    assert!(
        recorded_worktrees(&project).contains(&canonical(&folder)),
        "the worktree record was removed: {error}"
    );
}

#[test]
fn s4a_repair3_record_lookup_that_fails_after_the_add_says_git_did_not_answer_and_removes_nothing()
{
    if is_child() {
        return record_lookup_scenario(false);
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_record_lookup_that_fails_after_the_add_says_git_did_not_answer_and_removes_nothing",
        )
        .stand_in(vec!["late-fail|*||instead|fail|||1000".to_string()])
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

#[test]
fn s4a_repair3_record_lookup_that_hangs_after_the_add_says_git_did_not_answer_and_removes_nothing()
{
    if is_child() {
        return record_lookup_scenario(true);
    }
    run_child(
        ChildSpec::new(
            "s4a_repair3_record_lookup_that_hangs_after_the_add_says_git_did_not_answer_and_removes_nothing",
        )
        .stand_in(vec!["late-hang|*||instead|hang|||1".to_string()])
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

// --- A user branch below our name ----------------------------------------------------------------

#[test]
fn s4a_repair3_users_branch_below_our_name_makes_the_name_taken_and_the_next_number_is_used() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    git(&project, &["branch", "shipment/fix/sub"]);
    let commit = git(&project, &["rev-parse", "refs/heads/shipment/fix/sub"]);

    let made = create(&project, "fix").expect(
        "Git cannot make shipment/fix next to shipment/fix/sub, so the next number is used",
    );

    assert_eq!(made.branch, "shipment/fix-2");
    assert_eq!(
        Path::new(&made.path).file_name().unwrap(),
        "fix-2",
        "the folder does not carry the next number"
    );
    assert_working_worktree(
        &project,
        &made,
        "next to the user's branch shipment/fix/sub",
    );
    assert_users_branch_untouched(&project, "shipment/fix/sub", &commit);
}

// ---------------------------------------------------------------------------------------------
// Fourth round of M0-P3 (design-worktree-create-4: true messages; design-worktree-folder: the
// worktree folder is `<parent>/shipment-worktrees/<project>/<task>`). What the user reads is
// asserted as a sentence, not as a word somewhere in the text.
// ---------------------------------------------------------------------------------------------

/// Slow-machine room for the tests that make Git hang: every Git step that changes something
/// shares this limit (assumption A1 variable), so an ordinary step has plenty of time.
const HANG_LIMIT_MS: &str = "6000";

fn make_link(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("could not make a symbolic link");
    #[cfg(windows)]
    {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("cmd must be available to make a junction");
        assert!(
            made.status.success(),
            "mklink /J failed: {}{}",
            String::from_utf8_lossy(&made.stdout),
            String::from_utf8_lossy(&made.stderr)
        );
    }
}

/// The warning of a failed or stopped post-checkout hook (rules A2 and A3): it names the hook, does
/// not claim that the worktree is ready, says the project's files are in place and that what
/// the hook sets up may be missing or incomplete.
fn assert_hook_warning_is_honest(warning: &str) {
    let lower = warning.to_lowercase();
    assert!(
        lower.contains("post-checkout"),
        "the warning does not name the hook: {warning}"
    );
    assert!(
        !lower.contains("worktree is ready"),
        "the warning says the worktree is ready although the hook did not finish well: {warning}"
    );
    assert!(
        lower.contains("files")
            && ["in place", "checked out", "are there"]
                .iter()
                .any(|phrase| lower.contains(phrase)),
        "the warning does not say that the project's files are in place: {warning}"
    );
    assert!(
        lower.contains("missing") || lower.contains("incomplete"),
        "the warning does not say that what the hook sets up may be missing or incomplete: \
         {warning}"
    );
}

/// What a plain `git worktree add` shows before and after the hook; never the reason of a hook.
fn assert_not_gits_progress_line(warning: &str) {
    for progress in ["Preparing worktree", "HEAD is now at"] {
        assert!(
            !warning.contains(progress),
            "the warning gives Git's own progress line ({progress}) as the reason: {warning}"
        );
    }
}

/// Rule A1: the wording of a timeout while Git makes the worktree.
fn assert_took_too_long_wording(error: &str) {
    let lower = error.to_lowercase();
    assert!(
        lower.contains("took too long to make the worktree"),
        "the error does not say that Git took too long to make the worktree: {error}"
    );
    assert!(
        lower.contains("was stopped") || lower.contains("could not confirm that it ended"),
        "the error does not say whether Git was stopped: {error}"
    );
    assert!(
        !lower.contains("stopped before it filled"),
        "the error says Git 'stopped' although Shipment stopped it: {error}"
    );
}

// --- A1: a failure with a record but no index gives Git's own reason -------------------------------

/// The stand-in registers the worktree on our branch without filling it (so there is a record and
/// no index file) and then fails with Git's own reason.
fn half_filled_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let folder = scratch.worktrees().join("fix-cart-total");
    let branch = "shipment/fix-cart-total";

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("half"),
        1,
        "the add was never replaced, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a failed add must end the create with an error")
        .to_string();
    assert!(
        error.contains("disk full while writing the index"),
        "the error does not give Git's own reason: {error}"
    );
    assert!(
        !error.to_lowercase().contains("took too long"),
        "the error says Git took too long, but it failed at once: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, branch);
    assert!(
        error.to_lowercase().contains("record"),
        "the error does not name the worktree record that is left: {error}"
    );
    assert!(folder.is_dir(), "the folder was removed: {error}");
    assert!(
        has_branch(&project, branch),
        "the branch was removed: {error}"
    );
    assert!(
        recorded_worktrees(&project).contains(&canonical(&folder)),
        "the worktree record was removed: {error}"
    );
}

#[test]
fn s4a_round4_a1_failure_with_a_record_but_no_index_gives_gits_own_reason_and_removes_nothing() {
    if is_child() {
        return half_filled_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a1_failure_with_a_record_but_no_index_gives_gits_own_reason_and_removes_nothing",
        )
        .stand_in(vec![
            "half|worktree|add|instead|half-add|fatal: disk full while writing the index||1"
                .to_string(),
        ]),
    );
}

// --- A2 and A3: what the user reads when the project's hook fails --------------------------------

#[test]
fn s4a_round4_a2_failing_hook_warning_gives_the_hooks_last_line_not_gits_progress_line() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    // Several lines, some on stderr and the last one on stdout (Git shows both on its stderr),
    // blank lines in between and at the end.
    install_post_checkout(
        &project,
        &log,
        "echo 'checking 12 files' >&2\necho 'warning: slow disk' >&2\necho >&2\n\
         echo 'lint failed: 3 problems in src/lib.txt'\necho\necho >&2\nexit 1",
    );

    let made = create(&project, "Fix cart total").expect("a failing hook must not fail the create");

    let warning = made
        .warning
        .clone()
        .expect("a failing hook gives a warning");
    assert!(
        warning.contains("lint failed: 3 problems in src/lib.txt"),
        "the warning does not give the hook's own last non-empty line: {warning}"
    );
    assert!(
        !warning.contains("checking 12 files"),
        "the warning gives the hook's first line, not its last: {warning}"
    );
    assert_not_gits_progress_line(&warning);
    assert_hook_warning_is_honest(&warning);
    assert!(
        !warning.to_lowercase().contains("index.lock"),
        "the warning talks about a lock that does not exist: {warning}"
    );
    assert_working_worktree(&project, &made, "after a hook that failed with a message");
}

#[test]
fn s4a_round4_a2_silent_failing_hook_warning_gives_the_exit_status() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    install_post_checkout(&project, &log, "exit 1");

    let made = create(&project, "Fix cart total").expect("a failing hook must not fail the create");

    let warning = made
        .warning
        .clone()
        .expect("a failing hook gives a warning");
    let lower = warning.to_lowercase();
    assert!(
        lower.contains("exit code: 1") || lower.contains("exit status: 1"),
        "a hook that printed nothing must show its exit status (Rust says 'exit code: 1' on \
         Windows and 'exit status: 1' elsewhere): {warning}"
    );
    assert_not_gits_progress_line(&warning);
    assert_hook_warning_is_honest(&warning);
    assert!(
        !lower.contains("index.lock"),
        "the warning talks about a lock that does not exist: {warning}"
    );
}

/// The hook makes `index.lock` in its own worktree's Git folder and then fails or never ends.
fn index_lock_scenario(hangs: bool) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    let ending = if hangs { "sleep 30\nexit 1" } else { "exit 1" };
    install_post_checkout(
        &project,
        &log,
        &format!("d=$(git rev-parse --absolute-git-dir)\n: > \"$d/index.lock\"\n{ending}"),
    );

    let started = Instant::now();
    let result = within(
        Duration::from_secs(60),
        "a create whose hook leaves a lock",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();

    if hangs {
        assert!(
            waited < Duration::from_secs(25),
            "the create waited {waited:?} for a hook that takes 30 s, with the limit at \
             {HANG_LIMIT_MS} ms"
        );
    }
    let made = result.expect("a hook that fails or is stopped must not fail the create");
    let warning = made.warning.clone().expect("a failed hook gives a warning");
    let lower = warning.to_lowercase();
    assert_hook_warning_is_honest(&warning);
    assert!(
        lower.contains("index.lock"),
        "the warning does not name the index.lock the hook left: {warning}"
    );
    assert!(
        lower.contains("fail") && lower.contains("until"),
        "the warning does not say that Git commands in the folder will fail until the lock is \
         gone: {warning}"
    );
    let git_dir = PathBuf::from(git(
        Path::new(&made.path),
        &["rev-parse", "--absolute-git-dir"],
    ));
    assert!(
        git_dir.join("index.lock").is_file(),
        "Shipment deleted the lock the hook made: {warning}"
    );
    assert!(
        Path::new(&made.path).join("hello.txt").is_file(),
        "the project's files are not in the worktree"
    );
}

#[test]
fn s4a_round4_a3_hook_that_leaves_index_lock_and_fails_names_the_lock_and_leaves_it() {
    index_lock_scenario(false);
}

#[test]
fn s4a_round4_a3_hook_that_leaves_index_lock_and_never_ends_names_the_lock_and_leaves_it() {
    if is_child() {
        return index_lock_scenario(true);
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a3_hook_that_leaves_index_lock_and_never_ends_names_the_lock_and_leaves_it",
        )
        .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

// --- A4: dubious ownership and the language of Shipment's own lookups ----------------------------

/// Real Git is told that another user owns every project (`GIT_TEST_ASSUME_DIFFERENT_OWNER`). It is
/// set only in the child process, after the project is made.
fn dubious_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    std::env::set_var("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
    let probe = Command::new("git")
        .arg("-C")
        .arg(&project)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .unwrap();
    assert!(
        !probe.status.success()
            && String::from_utf8_lossy(&probe.stderr).contains("dubious ownership"),
        "GIT_TEST_ASSUME_DIFFERENT_OWNER=1 does not make this Git report dubious ownership, so \
         nothing can be tested: {}",
        String::from_utf8_lossy(&probe.stderr)
    );

    let result = create(&project, "Fix cart total");
    std::env::remove_var("GIT_TEST_ASSUME_DIFFERENT_OWNER");

    let error = result
        .expect_err("a project that another user owns is refused")
        .to_string();
    assert!(
        error.contains("dubious ownership"),
        "the error does not give Git's own line about dubious ownership: {error}"
    );
    assert!(
        error.contains("git config --global --add safe.directory"),
        "the error does not show the command that Git suggests (the user needs it): {error}"
    );
    assert!(
        error.contains("To add an exception for this directory"),
        "the error is not Git's full help: {error}"
    );
    assert!(
        !scratch.outer().exists(),
        "a worktrees folder was made for a project that was refused"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
}

#[test]
fn s4a_round4_a4_dubious_ownership_shows_gits_full_help_with_the_safe_directory_command() {
    if is_child() {
        return dubious_scenario();
    }
    run_child(ChildSpec::new(
        "s4a_round4_a4_dubious_ownership_shows_gits_full_help_with_the_safe_directory_command",
    ));
}

/// A lookup fails with several lines whose first one is Git's own `fatal:` line.
fn lookup_error_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert!(
        stand_in.fired("lookup") >= 1,
        "the branch list was never asked for, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a branch list that cannot be read ends the create")
        .to_string();
    assert!(
        error.contains("fatal: could not read the list of branches"),
        "the error does not keep Git's own fatal line: {error}"
    );
    assert!(!scratch.outer().exists());
    assert_eq!(listed_branches(&project), Vec::<String>::new());
}

#[test]
fn s4a_round4_a4_error_from_a_lookup_keeps_gits_own_fatal_line_when_it_is_the_first() {
    if is_child() {
        return lookup_error_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a4_error_from_a_lookup_keeps_gits_own_fatal_line_when_it_is_the_first",
        )
        .stand_in(vec![
            "lookup|for-each-ref||instead|refuse|fatal: could not read the list of branches\\nhint: try again later\\nplease check the disk||1000"
                .to_string(),
        ]),
    );
}

/// The language variable of every Git call a create makes, from the stand-in's log: `LC_ALL=C`
/// for the lookups; the calls that change something (and may start a hook or filter) see what
/// the process that started the create had.
fn lc_all_scenario(parent: Option<&str>) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    stand_in.forget_calls();

    let made = create(&project, "Fix cart total").expect("create must succeed");
    let calls = stand_in.lc_all_calls();

    let expected = parent.unwrap_or("<unset>");
    let (mut lookups, mut adds, mut claims) = (0, 0, 0);
    for (value, args) in &calls {
        let words: Vec<&str> = args.split(' ').collect();
        let mut at = 0;
        while at < words.len() {
            match words[at] {
                "-c" | "-C" => at += 2,
                word if word.starts_with('-') => at += 1,
                _ => break,
            }
        }
        let sub = words.get(at).copied().unwrap_or("");
        let next = words.get(at + 1).copied().unwrap_or("");
        match (sub, next) {
            ("worktree", "add") => {
                adds += 1;
                assert_eq!(
                    value, expected,
                    "`git worktree add` (it starts the project's hook and filters) got another \
                     LC_ALL than the process had: {args}"
                );
            }
            ("branch", _) | ("update-ref", _) => {
                claims += 1;
                assert_eq!(
                    value, expected,
                    "a call that changes a reference (and may start the reference-transaction \
                     hook) got another LC_ALL than the process had: {args}"
                );
            }
            _ => {
                lookups += 1;
                assert_eq!(
                    value, "C",
                    "a lookup of Shipment's own did not run with LC_ALL=C: {args}"
                );
            }
        }
    }
    assert_eq!(adds, 1, "calls: {calls:?}");
    assert!(claims >= 1, "calls: {calls:?}");
    assert!(lookups >= 3, "calls: {calls:?}");
    assert!(Path::new(&made.path).join("hello.txt").is_file());
}

#[test]
fn s4a_round4_a4_lookups_run_with_lc_all_c_and_the_add_keeps_a_different_value_of_the_parent() {
    if is_child() {
        return lc_all_scenario(Some("de_DE.UTF-8"));
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a4_lookups_run_with_lc_all_c_and_the_add_keeps_a_different_value_of_the_parent",
        )
        .stand_in(Vec::new())
        .env("LC_ALL", "de_DE.UTF-8"),
    );
}

#[test]
fn s4a_round4_a4_lookups_run_with_lc_all_c_and_the_add_stays_without_it_when_the_parent_has_none() {
    if is_child() {
        return lc_all_scenario(None);
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a4_lookups_run_with_lc_all_c_and_the_add_stays_without_it_when_the_parent_has_none",
        )
        .stand_in(Vec::new())
        .remove_env("LC_ALL"),
    );
}

// --- A5: undo never removes a link --------------------------------------------------------------

/// The add fails after the stand-in replaced our empty folder by a link to a folder that has a
/// file of its own. Undo must leave the link in place and say so.
fn link_in_place_of_the_folder_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let target = scratch.base.join("proj-target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("marker.txt"), "theirs").unwrap();
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("link"),
        1,
        "the folder was never replaced by a link, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a failed add ends the create with an error")
        .to_string();
    let linked = PathBuf::from(read_trimmed(&stand_in.dir.join("linked")));
    assert!(!linked.as_os_str().is_empty(), "the stand-in made no link");
    assert!(
        target.join("marker.txt").is_file(),
        "the file in the folder the link points to was deleted: {error}"
    );
    assert!(
        linked.join("marker.txt").is_file(),
        "the link that took the place of our folder was removed: {error}"
    );
    assert!(
        mentions_path(&error, &linked),
        "the link is left in place but the error does not name it ({}): {error}",
        linked.display()
    );
}

#[test]
fn s4a_round4_a5_undo_leaves_a_link_that_took_the_place_of_our_folder_and_names_it() {
    if is_child() {
        return link_in_place_of_the_folder_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a5_undo_leaves_a_link_that_took_the_place_of_our_folder_and_names_it",
        )
        .stand_in(vec![
            "link|worktree|add|instead|link-fail|$PROJECT-target||1".to_string(),
        ]),
    );
}

// --- A6: an error after an abandoned try names what that try left --------------------------------

/// A stranger makes our folder after the claim, and the branch of that abandoned try cannot be
/// deleted (a lock), so the create goes on as `fix-cart-total-2`. Then the second try fails.
fn abandoned_try_scenario(second_fails_at_the_claim: bool) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    let theirs = scratch.worktrees().join("fix-cart-total");

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("stranger"),
        1,
        "the first try was never abandoned, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    assert_eq!(
        stand_in.fired("second"),
        1,
        "the second try never failed, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("the second try fails, so the create ends with an error")
        .to_string();
    assert!(theirs.is_dir(), "their folder was removed");
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch that could not be deleted is gone"
    );
    assert!(
        names_branch(&error, "shipment/fix-cart-total"),
        "the first try left the branch shipment/fix-cart-total in place, but the error of the \
         second try does not name it (second try failed at the {}): {error}",
        if second_fails_at_the_claim {
            "claim"
        } else {
            "add"
        }
    );
}

#[test]
fn s4a_round4_a6_claim_that_fails_after_an_abandoned_try_names_what_that_try_left() {
    if is_child() {
        return abandoned_try_scenario(true);
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a6_claim_that_fails_after_an_abandoned_try_names_what_that_try_left",
        )
        .stand_in(vec![
            "stranger|branch|shipment/fix-cart-total|after|mkdir|$WORKTREES/fix-cart-total||1"
                .to_string(),
            format!("lock|branch|shipment/fix-cart-total|after|write|{BRANCH_LOCK}|locked|1"),
            "second|branch|shipment/fix-cart-total-2|instead|fail|||1".to_string(),
        ]),
    );
}

#[test]
fn s4a_round4_a6_add_that_fails_after_an_abandoned_try_names_what_that_try_left() {
    if is_child() {
        return abandoned_try_scenario(false);
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a6_add_that_fails_after_an_abandoned_try_names_what_that_try_left",
        )
        .stand_in(vec![
            "stranger|branch|shipment/fix-cart-total|after|mkdir|$WORKTREES/fix-cart-total||1"
                .to_string(),
            format!("lock|branch|shipment/fix-cart-total|after|write|{BRANCH_LOCK}|locked|1"),
            "second|worktree|add|instead|fail|||1".to_string(),
        ]),
    );
}

// --- A7: a `.git` that is a link, a cwd that is not absolute --------------------------------------

#[test]
fn s4a_round4_a7_dot_git_that_is_a_link_is_refused_with_a_full_sentence() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let real = scratch.base.join("real-git");
    fs::rename(project.join(".git"), &real).unwrap();
    make_link(&project.join(".git"), &real);
    assert_eq!(
        git(&project, &["rev-parse", "--is-inside-work-tree"]),
        "true",
        "Git does not see the project through the link, so the scenario is not the one intended"
    );

    let error = create(&project, "Fix cart total")
        .expect_err("a project whose .git is a link is refused")
        .to_string();

    let lower = error.to_lowercase();
    assert!(
        lower.contains(".git")
            && ["link", "junction", "symbolic"]
                .iter()
                .any(|word| lower.contains(word)),
        "the refusal does not say that .git is a link: {error}"
    );
    assert!(
        !error.contains("()") && !error.contains("( )"),
        "the refusal has empty brackets where a reason should be: {error}"
    );
    assert!(
        error.trim_end().ends_with(|c: char| c != ',' && c != ':'),
        "the refusal is not a finished sentence: {error}"
    );
    assert!(!scratch.outer().exists(), "a worktrees folder was made");
    assert_eq!(listed_branches(&project), Vec::<String>::new());
}

/// Runs in a child process whose current folder is the scratch area, so that `proj` is a path
/// that would work if it were taken relative to that folder.
fn relative_cwd_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    stand_in.forget_calls();
    let here = std::env::current_dir().unwrap();
    std::env::set_current_dir(&scratch.base).unwrap();
    let base_name = scratch
        .base
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut errors = Vec::new();
    for cwd in [
        "proj".to_string(),
        "./proj/src".to_string(),
        format!("../{base_name}/proj"),
    ] {
        errors.push((cwd.clone(), create(Path::new(&cwd), "Fix cart total")));
    }
    std::env::set_current_dir(here).unwrap();

    let calls = stand_in.git_calls();
    for (cwd, result) in errors {
        let error = result
            .expect_err("a cwd that is not an absolute path is refused")
            .to_string();
        assert!(
            error.to_lowercase().contains("absolute"),
            "the refusal of {cwd:?} does not say that the folder must be an absolute path: {error}"
        );
    }
    assert_eq!(
        calls, "",
        "Git was asked something before the relative folder was refused:\n{calls}"
    );
    assert!(!scratch.outer().exists(), "a worktrees folder was made");
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_a7_cwd_that_is_not_absolute_is_refused_before_anything_is_asked_or_made() {
    if is_child() {
        return relative_cwd_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_a7_cwd_that_is_not_absolute_is_refused_before_anything_is_asked_or_made",
        )
        .stand_in(Vec::new()),
    );
}

// --- A8: the test variable still limits every changing Git call ------------------------------------
//
// The 15 minutes for `git worktree add` (and the 5 for the other calls) cannot be tested in any
// reasonable time. What can be tested is that the variable still shortens the claim of the branch,
// the call that must keep a limit of its own next to the longer one for the add.

fn claim_that_never_answers_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);

    stand_in.arm();
    let started = Instant::now();
    let result = within(
        Duration::from_secs(40),
        "a create whose claim never ends",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();
    stand_in.disarm();

    assert!(
        stand_in.hanging("claim"),
        "the claim of the branch never hung, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    assert!(
        waited < Duration::from_secs(25),
        "the create waited {waited:?} for a claim that never ends, with the limit at \
         {HANG_LIMIT_MS} ms ({GIT_LIMIT_VAR})"
    );
    let error = result
        .expect_err("a claim that never ends is an error")
        .to_string();
    assert!(
        error.contains("took too long to make the branch"),
        "the error does not say that Git took too long to make the branch: {error}"
    );
    assert_nothing_left(&scratch, &project);
}

#[test]
fn s4a_round4_a8_test_variable_still_limits_the_claim_of_the_branch() {
    if is_child() {
        return claim_that_never_answers_scenario();
    }
    run_child(
        ChildSpec::new("s4a_round4_a8_test_variable_still_limits_the_claim_of_the_branch")
            .stand_in(vec![
                "claim|branch|shipment/fix-cart-total|instead|hang|||1".to_string(),
            ])
            .env(GIT_LIMIT_VAR, HANG_LIMIT_MS),
    );
}

// --- F1 and F2: where the worktree goes -------------------------------------------------------------

#[test]
fn s4a_round4_f1_create_from_another_linked_worktree_uses_the_projects_own_folder() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);

    let first = create(&project, "First task").expect("first create");
    let second = create(Path::new(&first.path), "Second task")
        .expect("a create from inside a linked worktree of the project");

    assert!(
        same_path(&first.path, &scratch.worktrees().join("first-task")),
        "first: {}",
        first.path
    );
    assert!(
        same_path(&second.path, &scratch.worktrees().join("second-task")),
        "the second worktree must be in {} like the first, got {}",
        scratch.worktrees().display(),
        second.path
    );
    assert_eq!(sorted_names(&scratch.outer()), vec!["proj".to_string()]);
    assert!(
        !Path::new(&first.path).join("shipment-worktrees").exists(),
        "a folder for worktrees was made inside a worktree"
    );
    assert_working_worktree(&project, &second, "made from a linked worktree");
}

#[test]
fn s4a_round4_f2_two_projects_share_the_outer_folder_and_keep_their_own_subfolders() {
    let scratch = Scratch::new();
    let first = make_repo(&scratch);
    let second = scratch.base.join("Other App");
    make_repo_at(&second);

    let in_first = create(&first, "Fix cart total").expect("create in the first project");
    let in_second = create(&second, "Fix cart total").expect("create in the second project");

    assert_eq!(in_first.branch, "shipment/fix-cart-total");
    assert_eq!(
        in_second.branch, "shipment/fix-cart-total",
        "the number must not be added only because another project has the same task"
    );
    assert!(
        same_path(
            &in_first.path,
            &scratch.outer().join("proj").join("fix-cart-total")
        ),
        "first: {}",
        in_first.path
    );
    assert!(
        same_path(
            &in_second.path,
            &scratch.outer().join("Other App").join("fix-cart-total")
        ),
        "second: {}",
        in_second.path
    );
    assert_eq!(
        sorted_names(&scratch.outer()),
        vec!["Other App".to_string(), "proj".to_string()]
    );
    assert_working_worktree(&first, &in_first, "first project");
    assert_working_worktree(&second, &in_second, "second project");
}

// --- F3: a failed create removes what it made and nothing else ---------------------------------------

/// A project whose checkout fails (a required filter that exits 1).
fn failing_project(scratch: &Scratch) -> PathBuf {
    project_with_filter(scratch, "hello.txt", "exit 1")
}

/// The create fails and leaves no branch and no record; afterwards (the filter removed) a create
/// lands in the folder the design names, which proves that the folders were usable.
fn failed_create_then_a_good_one(scratch: &Scratch, project: &Path) {
    let error = create(project, "Fix cart total")
        .expect_err("a failing checkout is refused")
        .to_string();
    assert_eq!(
        listed_branches(project),
        Vec::<String>::new(),
        "a branch was left behind: {error}"
    );
    assert_eq!(
        recorded_worktrees(project),
        vec![canonical(project)],
        "a worktree record was left behind: {error}"
    );
    assert!(
        !scratch.worktrees().join("fix-cart-total").exists(),
        "the task folder was left behind: {error}"
    );
}

fn after_failure_a_good_create_lands_in_the_layout(scratch: &Scratch, project: &Path) {
    git(project, &["config", "--unset", "filter.boom.smudge"]);
    git(project, &["config", "--unset", "filter.boom.required"]);
    let made = create(project, "Fix cart total").expect("the create after a failed one");
    assert!(
        same_path(&made.path, &scratch.worktrees().join("fix-cart-total")),
        "the worktree must be in {}, got {}",
        scratch.worktrees().display(),
        made.path
    );
    assert_working_worktree(project, &made, "the create after a failed one");
}

#[test]
fn s4a_round4_f3_failed_create_removes_the_folders_it_made() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);

    failed_create_then_a_good_one(&scratch, &project);

    assert!(
        !scratch.outer().exists(),
        "the folder for worktrees that this request made was left behind: {:?}",
        sorted_names(&scratch.outer())
    );
    after_failure_a_good_create_lands_in_the_layout(&scratch, &project);
}

#[test]
fn s4a_round4_f3_failed_create_keeps_an_outer_folder_that_was_there_even_when_empty() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);
    fs::create_dir_all(scratch.outer()).unwrap();

    failed_create_then_a_good_one(&scratch, &project);

    assert!(
        scratch.outer().is_dir(),
        "the outer folder that was there is gone"
    );
    assert_eq!(
        sorted_names(&scratch.outer()),
        Vec::<String>::new(),
        "the project's folder, made by this request, was left behind"
    );
    after_failure_a_good_create_lands_in_the_layout(&scratch, &project);
}

#[test]
fn s4a_round4_f3_failed_create_keeps_both_folders_when_both_were_there_even_when_empty() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);
    fs::create_dir_all(scratch.worktrees()).unwrap();

    failed_create_then_a_good_one(&scratch, &project);

    assert!(
        scratch.worktrees().is_dir(),
        "the project's folder that was there is gone"
    );
    assert_eq!(sorted_names(&scratch.worktrees()), Vec::<String>::new());
    after_failure_a_good_create_lands_in_the_layout(&scratch, &project);
}

#[test]
fn s4a_round4_f3_failed_create_leaves_other_projects_in_the_outer_folder_alone() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);
    let others = scratch.outer().join("other-project");
    fs::create_dir_all(&others).unwrap();
    fs::write(others.join("keep.txt"), "not ours\n").unwrap();

    failed_create_then_a_good_one(&scratch, &project);

    assert_eq!(read_trimmed(&others.join("keep.txt")), "not ours");
    assert_eq!(
        sorted_names(&scratch.outer()),
        vec!["other-project".to_string()],
        "the project's folder, made by this request, was left behind"
    );
    after_failure_a_good_create_lands_in_the_layout(&scratch, &project);
}

#[test]
fn s4a_round4_f3_failed_create_keeps_what_else_is_in_the_projects_folder() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);
    fs::create_dir_all(scratch.worktrees()).unwrap();
    fs::write(scratch.worktrees().join("keep.txt"), "not ours\n").unwrap();

    failed_create_then_a_good_one(&scratch, &project);

    assert_eq!(
        read_trimmed(&scratch.worktrees().join("keep.txt")),
        "not ours"
    );
    assert_eq!(
        sorted_names(&scratch.worktrees()),
        vec!["keep.txt".to_string()]
    );
    after_failure_a_good_create_lands_in_the_layout(&scratch, &project);
}

/// Somebody puts a file into the project's folder (made by this request) just before the add,
/// which fails. The folder is not empty any more, so it stays, and so does `shipment-worktrees`.
fn stray_file_scenario() {
    let scratch = Scratch::new();
    let project = failing_project(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("stray"),
        1,
        "the file was never put into the folder, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a failing checkout is refused")
        .to_string();
    let added = stand_in
        .git_calls()
        .lines()
        .find(|line| line.contains("worktree add"))
        .unwrap_or_default()
        .replace('\\', "/")
        .to_lowercase();
    assert!(
        added.contains("/shipment-worktrees/proj/fix-cart-total"),
        "the worktree was not added in the projects own folder: {added}"
    );
    assert_eq!(
        read_trimmed(&scratch.worktrees().join("stray.txt")),
        "stray",
        "a file somebody put into the project's folder was deleted: {error}"
    );
    assert_eq!(
        sorted_names(&scratch.worktrees()),
        vec!["stray.txt".to_string()],
        "the folder holds something else than the stranger's file: {error}"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_f3_failed_create_keeps_a_project_folder_that_is_not_empty_any_more() {
    if is_child() {
        return stray_file_scenario();
    }
    run_child(
        ChildSpec::new(
            "s4a_round4_f3_failed_create_keeps_a_project_folder_that_is_not_empty_any_more",
        )
        .stand_in(vec![
            "stray|worktree|add|before|write|$WORKTREES/stray.txt|stray|1".to_string(),
        ]),
    );
}

// --- F4: the outer folder may vanish between two steps ------------------------------------------------
//
// The outer folder is shared by projects with different locks, so a failed create of another
// project may remove it (when it is empty) while this create is between two steps. The stand-in
// removes the empty outer folder right after the branch is claimed, before the folders are made. A
// race inside the two `create_dir` calls themselves cannot be placed by a stand-in for Git; it is
// not tested.

fn vanishing_outer_scenario() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    fs::create_dir_all(scratch.outer()).unwrap();

    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();

    assert_eq!(
        stand_in.fired("vanish"),
        1,
        "the outer folder was never removed after the claim, so nothing was tested. Git calls \
         made:\n{}",
        stand_in.calls()
    );
    let made = result.expect("a folder that vanished between two steps is made again");
    assert!(
        same_path(&made.path, &scratch.worktrees().join("fix-cart-total")),
        "the worktree must be in {}, got {}",
        scratch.worktrees().display(),
        made.path
    );
    assert_eq!(
        made.warning, None,
        "nothing went wrong that needs a warning"
    );
    assert_working_worktree(&project, &made, "after the outer folder vanished");
}

#[test]
fn s4a_round4_f4_outer_folder_that_vanishes_after_the_claim_is_made_again() {
    if is_child() {
        return vanishing_outer_scenario();
    }
    run_child(
        ChildSpec::new("s4a_round4_f4_outer_folder_that_vanishes_after_the_claim_is_made_again")
            .stand_in(vec![
                "vanish|branch|shipment/fix-cart-total|after|rmdir|$OUTER||1".to_string(),
            ]),
    );
}

// --- F5: never inside a Git project --------------------------------------------------------------------

/// A refusal that names `folder` and says it is a Git project; nothing was made.
fn assert_refused_inside_a_project(error: &str, folder: &Path) {
    assert!(
        mentions_path(error, folder),
        "the refusal does not name the folder {}: {error}",
        folder.display()
    );
    let lower = error.to_lowercase();
    assert!(
        lower.contains("git project") || lower.contains("repository"),
        "the refusal does not say that the folder is a Git project: {error}"
    );
}

#[test]
fn s4a_round4_f5_project_whose_own_folder_is_called_shipment_worktrees_is_refused() {
    let scratch = Scratch::new();
    let project = scratch.base.join("shipment-worktrees");
    make_repo_at(&project);
    let inside = sorted_names(&project);
    let beside = sorted_names(&scratch.base);

    let error = create(&project, "Fix cart total")
        .expect_err("worktrees must never be made inside the project")
        .to_string();

    assert_refused_inside_a_project(&error, &project);
    assert_eq!(
        sorted_names(&project),
        inside,
        "something was made inside the project"
    );
    assert_eq!(
        sorted_names(&scratch.base),
        beside,
        "a folder was made beside the project"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_f5_somebodys_git_project_at_shipment_worktrees_slash_name_is_refused() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let theirs = scratch.worktrees();
    make_repo_at(&theirs);
    let inside = sorted_names(&theirs);
    let their_branches = git(&theirs, &["branch", "--format=%(refname:short)"]);

    let error = create(&project, "Fix cart total")
        .expect_err("worktrees must never be made inside somebody's project")
        .to_string();

    assert_refused_inside_a_project(&error, &theirs);
    assert_eq!(
        sorted_names(&theirs),
        inside,
        "something was made inside their project"
    );
    assert_eq!(
        git(&theirs, &["branch", "--format=%(refname:short)"]),
        their_branches,
        "their project got a branch"
    );
    assert_eq!(sorted_names(&scratch.outer()), vec!["proj".to_string()]);
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_f5_shipment_worktrees_that_is_itself_a_git_project_is_refused() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    git(
        &scratch.base,
        &["init", "-q", "-b", "main", "shipment-worktrees"],
    );
    let inside = sorted_names(&scratch.outer());

    let error = create(&project, "Fix cart total")
        .expect_err("worktrees must never be made inside a Git project")
        .to_string();

    assert_refused_inside_a_project(&error, &scratch.outer());
    assert_eq!(
        sorted_names(&scratch.outer()),
        inside,
        "something was made in that project"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_f5_shipment_worktrees_with_a_dot_git_file_counts_as_a_git_project() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::create_dir_all(scratch.outer()).unwrap();
    fs::write(scratch.outer().join(".git"), "gitdir: ../proj/.git\n").unwrap();
    let inside = sorted_names(&scratch.outer());

    let error = create(&project, "Fix cart total")
        .expect_err("a folder with a .git file is a Git project")
        .to_string();

    assert_refused_inside_a_project(&error, &scratch.outer());
    assert_eq!(
        sorted_names(&scratch.outer()),
        inside,
        "something was made in that folder"
    );
    assert_eq!(listed_branches(&project), Vec::<String>::new());
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

// --- F6: a file where a folder is needed -----------------------------------------------------------------

fn assert_refused_for_a_file(error: &str, file: &Path) {
    assert!(
        mentions_path(error, file),
        "the refusal does not name the path {}: {error}",
        file.display()
    );
    assert!(
        error.to_lowercase().contains("file"),
        "the refusal does not say that the path is a file: {error}"
    );
}

#[test]
fn s4a_round4_f6_shipment_worktrees_that_is_a_file_is_refused_and_left_alone() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::write(scratch.outer(), "I am a file\n").unwrap();

    let error = create(&project, "Fix cart total")
        .expect_err("a file where the folder for worktrees belongs is refused")
        .to_string();

    assert_refused_for_a_file(&error, &scratch.outer());
    assert_eq!(read_trimmed(&scratch.outer()), "I am a file");
    assert!(scratch.outer().is_file());
    assert_eq!(
        listed_branches(&project),
        Vec::<String>::new(),
        "a branch stays"
    );
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

#[test]
fn s4a_round4_f6_project_folder_that_is_a_file_is_refused_and_left_alone() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::create_dir_all(scratch.outer()).unwrap();
    fs::write(scratch.worktrees(), "I am a file\n").unwrap();

    let error = create(&project, "Fix cart total")
        .expect_err("a file where the project's folder belongs is refused")
        .to_string();

    assert_refused_for_a_file(&error, &scratch.worktrees());
    assert_eq!(read_trimmed(&scratch.worktrees()), "I am a file");
    assert_eq!(sorted_names(&scratch.outer()), vec!["proj".to_string()]);
    assert_eq!(
        listed_branches(&project),
        Vec::<String>::new(),
        "a branch stays"
    );
    assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
}

// --- Round 4b: B2 a link to a folder that is not there, B3 Git's progress line in any language ------

const GERMAN_PROGRESS: &str =
    "Bereite Arbeitsverzeichnis vor (checke aus 'shipment/fix-cart-total')";

/// A link whose target was there when the link was made and is gone now.
fn make_broken_link(scratch: &Scratch, link: &Path) {
    let target = scratch.base.join("gone-folder");
    fs::create_dir_all(&target).unwrap();
    make_link(link, &target);
    fs::remove_dir(&target).unwrap();
    assert!(
        fs::symlink_metadata(link).is_ok() && fs::metadata(link).is_err(),
        "the test needs a link whose target is gone"
    );
}

fn assert_refused_for_a_broken_link(scratch: &Scratch, project: &Path, error: &str, link: &Path) {
    assert!(
        error.contains("is a link to a folder that cannot be found"),
        "the refusal does not say that the folder is a link to a folder that cannot be found: {error}"
    );
    assert!(
        mentions_path(error, link),
        "the refusal does not name the link {}: {error}",
        link.display()
    );
    assert!(
        fs::symlink_metadata(link).is_ok(),
        "the link was removed: {error}"
    );
    assert!(
        fs::metadata(link).is_err(),
        "something made the link's target: {error}"
    );
    assert!(!scratch.base.join("gone-folder").exists());
    assert_eq!(
        listed_branches(project),
        Vec::<String>::new(),
        "a branch stays: {error}"
    );
    assert_eq!(recorded_worktrees(project), vec![canonical(project)]);
}

#[test]
fn s4a_round4b_b2_shipment_worktrees_that_is_a_broken_link_is_refused_before_any_claim() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    make_broken_link(&scratch, &scratch.outer());

    let error = create(&project, "Fix cart total")
        .expect_err("a link to a folder that is not there is refused")
        .to_string();

    assert_refused_for_a_broken_link(&scratch, &project, &error, &scratch.outer());
}

#[test]
fn s4a_round4b_b2_project_folder_that_is_a_broken_link_is_refused_before_any_claim() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::create_dir_all(scratch.outer()).unwrap();
    make_broken_link(&scratch, &scratch.worktrees());

    let error = create(&project, "Fix cart total")
        .expect_err("a link to a folder that is not there is refused")
        .to_string();

    assert_refused_for_a_broken_link(&scratch, &project, &error, &scratch.worktrees());
    assert_eq!(sorted_names(&scratch.outer()), vec!["proj".to_string()]);
}

/// Git translated: the real `worktree add` runs, and its own first line ("Preparing worktree
/// (...)") is replaced by the German one, so no English progress line is left. The project's hook
/// then writes `tail`.
fn translated_git_scenario(tail: &str, check: fn(&str)) {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    install_post_checkout(&project, &log, tail);
    let stand_in = StandIn::open();
    stand_in.tell(&scratch, &project);
    stand_in.arm();
    let result = create(&project, "Fix cart total");
    stand_in.disarm();
    assert!(
        stand_in.dir.join("translated").exists(),
        "Git's progress line was never replaced, so nothing was tested. Git calls made:\n{}",
        stand_in.calls()
    );
    let made = result.expect("a failing hook must not fail the create");
    let warning = made.warning.expect("a failing hook gives a warning");
    assert!(
        !warning.contains("Preparing worktree"),
        "an English progress line is left, the scenario is wrong: {warning}"
    );
    check(&warning);
}

fn translated_git_rules() -> Vec<String> {
    vec![format!(
        "german|worktree|add|instead|translate|{GERMAN_PROGRESS}||1"
    )]
}

#[test]
fn s4a_round4b_b3_silent_failing_hook_behind_a_translated_git_gives_the_exit_status() {
    if is_child() {
        return translated_git_scenario("exit 1", |warning| {
            let lower = warning.to_lowercase();
            assert!(
                !warning.contains("Bereite Arbeitsverzeichnis"),
                "the warning gives Git's translated progress line as the reason: {warning}"
            );
            assert!(
                lower.contains("exit code: 1") || lower.contains("exit status: 1"),
                "a hook that printed nothing must show its exit status: {warning}"
            );
        });
    }
    run_child(
        ChildSpec::new(
            "s4a_round4b_b3_silent_failing_hook_behind_a_translated_git_gives_the_exit_status",
        )
        .stand_in(translated_git_rules()),
    );
}

#[test]
fn s4a_round4b_b3_hook_whose_last_line_mentions_the_branch_behind_a_translated_git_gives_that_line()
{
    if is_child() {
        return translated_git_scenario(
            "echo \"setup for 'shipment/fix-cart-total' failed: 3 problems\" >&2\nexit 1",
            |warning| {
                assert!(
                    warning.contains("setup for 'shipment/fix-cart-total' failed: 3 problems"),
                    "the hook's own line is dropped because it mentions the branch: {warning}"
                );
                assert!(
                    !warning.contains("Bereite Arbeitsverzeichnis"),
                    "the warning gives Git's translated progress line: {warning}"
                );
            },
        );
    }
    run_child(
        ChildSpec::new(
            "s4a_round4b_b3_hook_whose_last_line_mentions_the_branch_behind_a_translated_git_gives_that_line",
        )
        .stand_in(translated_git_rules()),
    );
}

#[test]
fn s4a_round4b_b3_hook_whose_only_line_mentions_the_branch_gives_that_line_with_ordinary_git() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let log = scratch.base.join("hook.log");
    install_post_checkout(
        &project,
        &log,
        "echo \"setup for 'shipment/fix-cart-total' failed\" >&2\nexit 1",
    );

    let made = create(&project, "Fix cart total").expect("a failing hook must not fail the create");

    let warning = made.warning.expect("a failing hook gives a warning");
    let lower = warning.to_lowercase();
    assert!(
        warning.contains("setup for 'shipment/fix-cart-total' failed"),
        "the hook's only line is dropped because it mentions the branch: {warning}"
    );
    assert!(
        !lower.contains("exit code: 1") && !lower.contains("exit status: 1"),
        "the exit status is shown although the hook said something: {warning}"
    );
}

#[test]
fn s4a_round4b_b3_git_failure_with_a_translated_progress_line_gives_gits_own_line() {
    if is_child() {
        let scratch = Scratch::new();
        let project = make_repo(&scratch);
        let stand_in = StandIn::open();
        stand_in.tell(&scratch, &project);
        stand_in.arm();
        let result = create(&project, "Fix cart total");
        stand_in.disarm();
        assert_eq!(
            stand_in.fired("german"),
            1,
            "Git was never made to fail, so nothing was tested. Git calls made:\n{}",
            stand_in.calls()
        );
        let error = result.expect_err("a failing add is refused").to_string();
        assert!(
            error.contains("the disk said no"),
            "the error does not give Git's own line: {error}"
        );
        assert!(
            !error.contains("Bereite Arbeitsverzeichnis"),
            "the error gives Git's translated progress line as the reason: {error}"
        );
        return;
    }
    run_child(
        ChildSpec::new(
            "s4a_round4b_b3_git_failure_with_a_translated_progress_line_gives_gits_own_line",
        )
        .stand_in(vec![format!(
            "german|worktree|add|instead|refuse|{GERMAN_PROGRESS}\\nthe disk said no||1"
        )]),
    );
}
