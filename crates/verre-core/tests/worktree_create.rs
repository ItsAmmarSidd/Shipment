//! M0-P3: the core starts a task in its own new Git worktree beside the project, without touching
//! the main folder, and refuses plainly when the folder is not a Git project.
//!
//! The request gate (flag off, paired device) lives in the request handler and is checked by
//! reading it, not here.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        Once, OnceLock,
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

    fn worktrees(&self) -> PathBuf {
        self.base.join("proj-worktrees")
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
    fs::create_dir_all(project.join("src")).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    fs::write(project.join("hello.txt"), "hello\n").unwrap();
    fs::write(project.join("src").join("lib.txt"), "lib\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    project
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
        !scratch.worktrees().exists(),
        "no -worktrees folder may be created"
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
    assert!(!project.join("src").join("proj-worktrees").exists());
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
}

#[test]
fn s4a_ac4_git_failure_leaves_nothing_behind() {
    let scratch = Scratch::new();
    let project = scratch.project();
    fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "--quiet", "--initial-branch=main"]);

    // No commit yet, so `git worktree add ... HEAD` fails after the names are chosen.
    let error = create(&project, "Fix cart total").expect_err("an empty repository is refused");

    assert!(!error.to_string().is_empty());
    assert!(
        !scratch.worktrees().exists(),
        "the worktrees folder must not be left behind"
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

/// The project has its main folder only: no extra folder, record, branch or worktrees folder.
fn assert_nothing_left(scratch: &Scratch, project: &Path) {
    assert!(
        !scratch.worktrees().exists(),
        "the worktrees folder was left behind: {:?}",
        sorted_names(&scratch.worktrees())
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
// write (file arg1 gets text arg2), foreign-add (another program registers its own worktree,
// on branch arg1, at the folder of a `git worktree add` call, and puts theirs.txt in it).
// In arg1 and arg2, $FOLDER is the folder of a `git worktree add` call. The stand-in writes only
// below the scratch folder the test names in `scope`.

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
    let project = fs::read_to_string(dir.join("project")).unwrap_or_default();
    text.replace("$FOLDER", &folder)
        .replace("$WORKDIR", &wd.to_string_lossy())
        .replace("$PROJECT", project.trim())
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
            if fs::write(&a1, a2.as_bytes()).is_err() {
                eprintln!("stand-in: could not write {a1}");
                exit(98);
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

    #[cfg(windows)]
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

    fn calls(&self) -> String {
        fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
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
        !scratch.worktrees().exists(),
        "the worktrees folder was left behind"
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
    assert!(!scratch.worktrees().exists());
    assert!(!project.join("sub-worktrees").exists());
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
// Second repair of M0-P3 (design-worktree-create-2): once anything could be in the folder,
// Shipment removes nothing, and says what it left. Every leftover is named in the error.
// ---------------------------------------------------------------------------------------------

// --- 1, 2 and the changed filter test: filling the folder fails ----------------------------------

#[test]
fn s4a_repair2_failed_checkout_filter_keeps_folder_and_branch_and_names_them() {
    let scratch = Scratch::new();
    let project = project_with_filter(&scratch, "hello.txt", "exit 1");
    let folder = scratch.worktrees().join("fix-cart-total");

    let error = create(&project, "Fix cart total")
        .expect_err("a failing checkout is refused")
        .to_string();

    assert!(folder.is_dir(), "the folder was removed: {error}");
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch was removed: {error}"
    );
    assert!(
        recorded_worktrees(&project).contains(&canonical(&folder)),
        "the worktree record was removed: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, "shipment/fix-cart-total");
    assert!(
        error.to_lowercase().contains("record"),
        "the error does not name the worktree record that is left: {error}"
    );
}

#[test]
fn s4a_repair2_file_another_program_puts_in_the_folder_while_filling_survives() {
    let scratch = Scratch::new();
    // The filter of src/lib.txt writes a new file into the folder, then fails.
    let project = project_with_filter(
        &scratch,
        "src/lib.txt",
        "cat >/dev/null; echo other > stranger.txt; exit 1",
    );
    let folder = scratch.worktrees().join("fix-cart-total");

    let error = create(&project, "Fix cart total")
        .expect_err("a failing checkout is refused")
        .to_string();

    assert_eq!(
        read_trimmed(&folder.join("stranger.txt")),
        "other",
        "the file another program put in the folder is gone (folder exists: {}): {error}",
        folder.exists()
    );
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch was removed: {error}"
    );
    assert!(
        recorded_worktrees(&project).contains(&canonical(&folder)),
        "the worktree record was removed: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, "shipment/fix-cart-total");
    assert!(
        error.to_lowercase().contains("record"),
        "the error does not name the worktree record that is left: {error}"
    );
}

#[test]
fn s4a_repair2_edit_to_a_file_already_written_while_filling_survives() {
    let scratch = Scratch::new();
    // hello.txt is written before src/lib.txt; the filter of src/lib.txt then edits hello.txt
    // and fails.
    let project = project_with_filter(
        &scratch,
        "src/lib.txt",
        "cat >/dev/null; echo edited by someone else > hello.txt; exit 1",
    );
    let folder = scratch.worktrees().join("fix-cart-total");

    let error = create(&project, "Fix cart total")
        .expect_err("a failing checkout is refused")
        .to_string();

    assert_eq!(
        read_trimmed(&folder.join("hello.txt")),
        "edited by someone else",
        "the edit someone else made to a written file is gone (folder exists: {}): {error}",
        folder.exists()
    );
    assert!(
        has_branch(&project, "shipment/fix-cart-total"),
        "the branch was removed: {error}"
    );
    assert_names_folder_and_branch(&error, &folder, "shipment/fix-cart-total");
}

// --- 3: somebody else registers a worktree at our folder -----------------------------------------

fn has_branch_anywhere(project: &Path, branch: &str) -> bool {
    !git(project, &["branch", "--list", branch]).is_empty()
}

fn foreign_scenario() {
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
        return foreign_scenario();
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
        return foreign_scenario();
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

fn planted_scenario(strict_branch: bool) {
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
        "the file was never planted, so nothing was tested (the registration must be \
         `git worktree add --no-checkout`, separate from filling). Git calls made:\n{}",
        stand_in.calls()
    );
    let error = result
        .expect_err("a folder that already holds a file of the commit cannot be filled")
        .to_string();
    assert_eq!(
        read_trimmed(&folder.join("hello.txt")),
        "mine",
        "the file that was in the folder before filling was overwritten or deleted: {error}"
    );
    assert!(
        mentions_path(&error, &folder),
        "the error does not name the folder {}: {error}",
        folder.display()
    );
    if strict_branch || has_branch(&project, "shipment/fix-cart-total") {
        assert!(
            has_branch(&project, "shipment/fix-cart-total"),
            "the branch was removed: {error}"
        );
        assert!(
            error.contains("shipment/fix-cart-total"),
            "the branch is left in place but the error does not name it: {error}"
        );
    }
}

#[test]
fn s4a_repair2_same_named_file_planted_before_registering_is_not_deleted() {
    if is_child() {
        return planted_scenario(false);
    }
    run_child(
        ChildSpec::new("s4a_repair2_same_named_file_planted_before_registering_is_not_deleted")
            .stand_in(vec![
                "plant|worktree|add|before|write|$FOLDER/hello.txt|mine|1".to_string(),
            ]),
    );
}

#[test]
fn s4a_repair2_same_named_file_planted_before_filling_is_not_overwritten() {
    if is_child() {
        return planted_scenario(true);
    }
    run_child(
        ChildSpec::new("s4a_repair2_same_named_file_planted_before_filling_is_not_overwritten")
            .stand_in(vec![
                "plant|worktree|--no-checkout|after|write|$FOLDER/hello.txt|mine|1".to_string(),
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
    install_post_checkout(&project, &log, "sleep 12\nexit 1");
    let started = Instant::now();
    let result = within(
        Duration::from_secs(20),
        "a create whose project hook never ends",
        {
            let project = project.clone();
            move || create(&project, "Fix cart total")
        },
    );
    let waited = started.elapsed();

    assert!(
        waited < Duration::from_secs(9),
        "the create waited {waited:?} for a hook that takes 12 s, with the limit at 2 s \
         (assumption A1: {GIT_LIMIT_VAR})"
    );
    let made = result.expect("a project hook that never ends must not fail the create");
    let warning = made.warning.clone().unwrap_or_default();
    assert!(
        warning.to_lowercase().contains("post-checkout"),
        "the result carries no warning naming the hook: {:?}",
        made.warning
    );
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
        .env(GIT_LIMIT_VAR, "2000"),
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
            assert_eq!(
                listed_branches(&project),
                Vec::<String>::new(),
                "a branch was left behind"
            );
            assert_eq!(recorded_worktrees(&project), vec![canonical(&project)]);
            assert!(!scratch.worktrees().exists());
        }
    }
    assert_eq!(
        git(&project, &["rev-parse", "refs/heads/shipment"]),
        commit,
        "the user's branch called shipment changed"
    );
}

// --- 9 and 10: a git that never answers ----------------------------------------------------------

/// A create bounded by A1 (2 s), then the next create in the same project must work.
fn never_answers_scenario(registering: bool) {
    let scratch = Scratch::new();
    let project = if registering {
        make_repo(&scratch)
    } else {
        project_with_filter(&scratch, "hello.txt", "sleep 12; cat")
    };
    let stand_in = registering.then(StandIn::open);
    if let Some(stand_in) = &stand_in {
        stand_in.tell(&scratch, &project);
        stand_in.arm();
    }
    let folder = scratch.worktrees().join("fix-cart-total");

    let started = Instant::now();
    let result = within(
        Duration::from_secs(20),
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
        waited < Duration::from_secs(9),
        "the create took {waited:?} with the limit at 2 s (assumption A1: {GIT_LIMIT_VAR})"
    );
    let error = result
        .expect_err("a git that never answers must end the create with an error")
        .to_string();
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
        .env(GIT_LIMIT_VAR, "2000"),
    );
}

#[test]
fn s4a_repair2_git_that_never_answers_while_filling_ends_in_bounded_time_and_deletes_nothing() {
    if is_child() {
        return never_answers_scenario(false);
    }
    // The smudge filter of hello.txt sleeps for 12 seconds, so filling outlasts the 2 s limit.
    run_child(
        ChildSpec::new(
            "s4a_repair2_git_that_never_answers_while_filling_ends_in_bounded_time_and_deletes_nothing",
        )
        .env(GIT_LIMIT_VAR, "2000"),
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
        Duration::from_secs(12),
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
        .env(GIT_LIMIT_VAR, "9000")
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
        mentions_path(&error, &scratch.worktrees()),
        "the error does not name the folder that could not be made, {}: {error}",
        scratch.worktrees().display()
    );
    let lower = error.to_lowercase();
    assert!(
        lower.contains("permission") || lower.contains("write"),
        "the error does not say that writing is not allowed: {error}"
    );
    assert_nothing_left(&scratch, &project);
}
