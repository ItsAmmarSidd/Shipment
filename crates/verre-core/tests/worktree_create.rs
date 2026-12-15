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
