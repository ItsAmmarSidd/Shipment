//! M0-P3: the core starts a task in its own new Git worktree beside the project, without touching
//! the main folder, and refuses plainly when the folder is not a Git project.
//!
//! The request gate (flag off, paired device) lives in the request handler and is checked by
//! reading it, not here.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
};

use verre_proto::rpc::WorktreeCreateParams;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A scratch area: `<tmp>/shipment-p3-<unique>/` holding the project and its sibling worktrees.
struct Scratch {
    base: PathBuf,
}

impl Scratch {
    fn new() -> Self {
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
        clear_readonly(&self.base);
        let _ = fs::remove_dir_all(&self.base);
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

// --- A stand-in for git, so a Git lookup can be made to fail or hang -------------------------
//
// The core finds git through PATH. These tests must not change PATH for the other tests in
// the process, so the test runs itself again as a child process whose PATH starts with a folder
// holding a stand-in `git`. The stand-in is compiled from the source below by `rustc` when the
// test runs, passes every call to the real git, and refuses or hangs only the first Git lookup
// (a command that reads a branch or commit) while its `armed` file exists.

const STAND_IN_SOURCE: &str = r#"
use std::{env, fs, path::Path, process::{exit, Command}, thread, time::Duration};

fn is_lookup(args: &[String]) -> bool {
    let mut i = 0;
    let mut sub = None;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "-C" => i += 2,
            a if a.starts_with('-') => i += 1,
            a => {
                sub = Some((a.to_string(), &args[i + 1..]));
                break;
            }
        }
    }
    let Some((sub, rest)) = sub else { return false };
    match sub.as_str() {
        "show-ref" | "for-each-ref" | "cat-file" => true,
        "rev-parse" => rest.iter().any(|a| a == "--verify"),
        "branch" => rest.iter().any(|a| {
            matches!(a.as_str(), "--list" | "--format" | "--show-current" | "--contains" | "--merged")
        }),
        _ => false,
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let dir = env::var("STAND_IN_DIR").unwrap();
    let dir = Path::new(&dir);
    if dir.join("armed").exists() && is_lookup(&args) {
        let counter = dir.join("count");
        let seen: u32 = fs::read_to_string(&counter).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0) + 1;
        let _ = fs::write(&counter, seen.to_string());
        let upto: u32 = env::var("STAND_IN_UPTO").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        if seen <= upto {
            if env::var("STAND_IN_MODE").as_deref() == Ok("hang") {
                thread::sleep(Duration::from_secs(30));
            }
            eprintln!("fatal: stand-in git refuses this lookup");
            exit(128);
        }
    }
    let status = Command::new(env::var("STAND_IN_REAL_GIT").unwrap()).args(&args).status();
    exit(status.ok().and_then(|s| s.code()).unwrap_or(1));
}
"#;

const CHILD_FLAG: &str = "SHIPMENT_REPAIR_TEST_CHILD";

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

/// Runs the test `name` again in a child process whose git refuses or hangs on the first
/// lookup(s). The child runs the real scenario; this returns once it has passed.
fn run_in_child_with_stand_in(name: &str, mode: &str, upto: u32) {
    let dir = std::env::temp_dir().join(format!(
        "shipment-p3-standin-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let source = dir.join("stand_in.rs");
    fs::write(&source, STAND_IN_SOURCE).unwrap();
    let stand_in = bin.join(if cfg!(windows) { "git.exe" } else { "git" });
    let built = Command::new(rustc())
        .args(["--edition", "2021", "-C", "opt-level=0"])
        .arg(&source)
        .arg("-o")
        .arg(&stand_in)
        .output()
        .expect("rustc must be available to build the stand-in git");
    assert!(
        built.status.success(),
        "could not build the stand-in git: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD_FLAG, "1")
        .env("PATH", path)
        .env("STAND_IN_DIR", &dir)
        .env("STAND_IN_REAL_GIT", real_git())
        .env("STAND_IN_MODE", mode)
        .env("STAND_IN_UPTO", upto.to_string())
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "the scenario failed in the child process:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A repository whose `shipment/fix-cart-total` branch is the user's own, with a commit that no
/// other branch has. Returns the project and that commit.
fn repo_with_users_branch(scratch: &Scratch) -> (PathBuf, String) {
    let project = make_repo(scratch);
    git(&project, &["checkout", "-q", "-b", "scratch-side"]);
    fs::write(project.join("mine.txt"), "the user's own work\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "the user's commit"]);
    git(&project, &["branch", "shipment/fix-cart-total"]);
    git(&project, &["checkout", "-q", "main"]);
    git(&project, &["branch", "-q", "-D", "scratch-side"]);
    let commit = git(
        &project,
        &["rev-parse", "refs/heads/shipment/fix-cart-total"],
    );
    (project, commit)
}

fn assert_users_branch_untouched(project: &Path, commit: &str) {
    let now = Command::new("git")
        .arg("-C")
        .arg(project)
        .args([
            "rev-parse",
            "--verify",
            "-q",
            "refs/heads/shipment/fix-cart-total",
        ])
        .output()
        .unwrap();
    assert!(
        now.status.success(),
        "the user's own branch shipment/fix-cart-total was deleted"
    );
    assert_eq!(
        String::from_utf8_lossy(&now.stdout).trim(),
        commit,
        "the user's own branch moved to another commit"
    );
}

/// The scenario for the three lookup tests: runs inside the child, where git is the stand-in.
fn lookup_scenario() {
    let scratch = Scratch::new();
    let (project, commit) = repo_with_users_branch(&scratch);
    let dir = PathBuf::from(std::env::var_os("STAND_IN_DIR").unwrap());

    fs::write(dir.join("armed"), "").unwrap();
    let result = create(&project, "Fix cart total");
    let _ = fs::remove_file(dir.join("armed"));
    let lookups_refused: u32 = fs::read_to_string(dir.join("count"))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);

    assert!(
        lookups_refused >= 1,
        "the create never made a Git lookup, so nothing was tested"
    );
    assert_users_branch_untouched(&project, &commit);
    let error = result.expect_err("a create whose Git lookup failed must stop with an error");
    assert!(!error.to_string().is_empty());
    assert!(
        recorded_worktrees(&project) == vec![canonical(&project)],
        "a worktree record was left behind"
    );
    assert!(
        !scratch.worktrees().exists(),
        "the worktrees folder was left behind"
    );
}

#[test]
fn s4a_repair_lookup_that_fails_once_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_in_child_with_stand_in(
        "s4a_repair_lookup_that_fails_once_stops_and_keeps_existing_branch",
        "fail",
        1,
    );
}

#[test]
fn s4a_repair_lookup_that_hangs_once_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_in_child_with_stand_in(
        "s4a_repair_lookup_that_hangs_once_stops_and_keeps_existing_branch",
        "hang",
        1,
    );
}

#[test]
fn s4a_repair_lookup_that_always_fails_stops_and_keeps_existing_branch() {
    if is_child() {
        return lookup_scenario();
    }
    run_in_child_with_stand_in(
        "s4a_repair_lookup_that_always_fails_stops_and_keeps_existing_branch",
        "fail",
        u32::MAX,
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
fn s4a_repair_failed_checkout_filter_leaves_nothing_behind() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::write(project.join(".gitattributes"), "hello.txt filter=boom\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "attributes"]);
    // The branch and the folder are made, then filling the folder fails.
    git(&project, &["config", "filter.boom.smudge", "exit 1"]);
    git(&project, &["config", "filter.boom.required", "true"]);

    let error = create(&project, "Fix cart total").expect_err("a failing checkout is refused");

    assert!(!error.to_string().is_empty());
    assert_nothing_left(&scratch, &project);
}

#[test]
fn s4a_repair_failing_checkout_hook_leaves_nothing_behind() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    // Git finishes the checkout, then reports failure because this hook fails.
    let hook = project.join(".git").join("hooks").join("post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let error = create(&project, "Fix cart total").expect_err("a failing hook is refused");

    assert!(!error.to_string().is_empty());
    assert_nothing_left(&scratch, &project);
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
