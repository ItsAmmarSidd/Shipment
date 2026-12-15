//! M0-P5: the core checks and deletes a task worktree without losing work, without touching the
//! main folder and without touching any agent's own files.
//!
//! Every test creates its own scratch area under the system temp folder and removes it again.
//! The request gate (flag off, paired device) lives in the request handler and is checked by
//! reading it, not here.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, SystemTime},
};

use fixtures::Fake;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};
use verre_agent_api::Agent;
use verre_core::{home::Home, registry::Registry, server::Server, Core};
use verre_proto::rpc::{
    ErrorCode, WorktreeCreateParams, WorktreeCreateResult, WorktreePathParams,
    WorktreeRemovalCheck, WorktreeRemoveParams, WorktreeRemoveResult,
};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().unwrap())
}

fn run<F: Future>(future: F) -> F::Output {
    rt().block_on(future)
}

/// A scratch area: `<tmp>/shipment-p5-<unique>/` holding the project, its sibling worktrees,
/// a user home and the core's own state folder.
struct Scratch {
    base: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("shipment-p5-{}-{n}-{nanos}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let canonical = base.canonicalize().unwrap();
        // Windows spells canonical paths with a `\\?\` prefix; users and Git never see it.
        let plain = match canonical.to_str().and_then(|t| t.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => canonical,
        };
        Self { base: plain }
    }

    fn project(&self) -> PathBuf {
        self.base.join("proj")
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn state(&self) -> PathBuf {
        self.base.join("state")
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
        // Never walk into a link: its target is somebody else's folder.
        if meta.is_dir() && !meta.file_type().is_symlink() {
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

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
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
        .expect("git must be installed to run these tests")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_out(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository on `main` with one commit: `hello.txt` and `src/lib.txt`. Build output folders
/// are ignored through `.git/info/exclude`, which is shared by every worktree.
fn make_repo(scratch: &Scratch) -> PathBuf {
    let project = scratch.project();
    fs::create_dir_all(project.join("src")).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    fs::write(project.join("hello.txt"), "hello\n").unwrap();
    fs::write(project.join("src").join("lib.txt"), "lib\n").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "first"]);
    exclude(&project, &["target/"]);
    project
}

fn exclude(project: &Path, patterns: &[&str]) {
    let info = project.join(".git").join("info");
    fs::create_dir_all(&info).unwrap();
    let file = info.join("exclude");
    let mut text = fs::read_to_string(&file).unwrap_or_default();
    for pattern in patterns {
        text.push_str(pattern);
        text.push('\n');
    }
    fs::write(file, text).unwrap();
}

struct Env {
    core: Arc<Core>,
}

/// A core whose state lives outside the user home (so the home folder stays exactly as the test
/// built it), with an empty agent registry.
fn env(scratch: &Scratch) -> Env {
    fs::create_dir_all(scratch.home()).unwrap();
    let home = Home::open(scratch.state(), scratch.home()).unwrap();
    let registry = Registry::new(Vec::<Arc<dyn Agent>>::new()).unwrap();
    Env {
        core: Core::new(home, registry),
    }
}

impl Env {
    fn create(&self, project: &Path, title: &str) -> WorktreeCreateResult {
        run(self.core.create_worktree(WorktreeCreateParams {
            cwd: project.to_string_lossy().into_owned(),
            title: title.to_string(),
        }))
        .expect("create worktree")
    }

    fn check(&self, path: &str) -> verre_agent_api::Result<WorktreeRemovalCheck> {
        run(check(&self.core, path))
    }

    fn remove(&self, path: &str, confirmed: u32) -> verre_agent_api::Result<WorktreeRemoveResult> {
        run(remove(&self.core, path, confirmed))
    }
}

async fn check(core: &Arc<Core>, path: &str) -> verre_agent_api::Result<WorktreeRemovalCheck> {
    core.check_worktree_removal(WorktreePathParams { path: path.into() })
        .await
}

async fn remove(
    core: &Arc<Core>,
    path: &str,
    confirmed: u32,
) -> verre_agent_api::Result<WorktreeRemoveResult> {
    core.remove_worktree(WorktreeRemoveParams {
        path: path.into(),
        confirmed_changed_files: confirmed,
    })
    .await
}

fn normalized(path: &str) -> String {
    path.trim_start_matches(r"\\?\")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn worktree_listed(project: &Path, path: &str) -> bool {
    let wanted = normalized(path);
    git(project, &["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .any(|listed| normalized(listed) == wanted)
}

fn branch_exists(project: &Path, branch: &str) -> bool {
    git_out(
        project,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .status
    .success()
}

/// Every file of a folder with its content, ignoring the `.git` folder.
fn files_of(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap();
            if relative.starts_with(".git") {
                continue;
            }
            let key = relative.to_string_lossy().replace('\\', "/");
            if path.is_dir() {
                out.insert(key, None);
                walk(root, &path, out);
            } else {
                out.insert(key, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Path, kind, size and modified time of everything under the given folders.
fn stamps(dirs: &[PathBuf]) -> BTreeMap<String, (bool, u64, SystemTime)> {
    fn walk(dir: &Path, out: &mut BTreeMap<String, (bool, u64, SystemTime)>) {
        let meta = fs::metadata(dir).unwrap();
        out.insert(
            dir.to_string_lossy().into_owned(),
            (meta.is_dir(), meta.len(), meta.modified().unwrap()),
        );
        if meta.is_dir() {
            for entry in fs::read_dir(dir).unwrap() {
                walk(&entry.unwrap().path(), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    for dir in dirs {
        walk(dir, &mut out);
    }
    out
}

fn blocked_with(check: &WorktreeRemovalCheck, keyword: &str) {
    let reason = check
        .blocked_reason
        .as_deref()
        .unwrap_or_else(|| panic!("expected a blocked reason containing {keyword:?}, got none"))
        .to_lowercase();
    assert!(
        reason.contains(keyword),
        "reason should contain {keyword:?}, got {reason:?}"
    );
}

fn make_dir_link(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let out = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mklink /J failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn s4d_ac1_clean_merged_worktree_removed_branch_deleted_main_unchanged() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let env = env(&scratch);

    let made = env.create(&project, "Fix cart total");
    let wt = PathBuf::from(&made.path);
    // A build folder: ignored by Git, so it is not "work" and must not hold the delete back.
    fs::create_dir_all(wt.join("target").join("debug")).unwrap();
    fs::write(wt.join("target").join("debug").join("out.bin"), "built").unwrap();

    let main_before = files_of(&project);
    let status_before = git(&project, &["status", "--porcelain"]);
    assert_eq!(status_before, "");

    let verdict = env.check(&made.path).expect("check");
    assert_eq!(verdict.blocked_reason, None);
    assert_eq!(verdict.changed_files, 0, "ignored files do not count");
    assert_eq!(verdict.branch.as_deref(), Some(made.branch.as_str()));
    assert!(verdict.branch_merged, "a fresh branch is merged into main");

    let removed = env.remove(&made.path, 0).expect("remove");

    assert!(!wt.exists(), "worktree folder must be gone");
    assert!(
        !worktree_listed(&project, &made.path),
        "git must no longer list the worktree"
    );
    assert!(
        !branch_exists(&project, &made.branch),
        "branch must be gone"
    );
    assert_eq!(removed.branch.as_deref(), Some(made.branch.as_str()));
    assert!(removed.branch_deleted);
    assert_eq!(removed.branch_kept_reason, None);

    assert_eq!(files_of(&project), main_before, "main folder files changed");
    assert_eq!(
        git(&project, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert_eq!(git(&project, &["status", "--porcelain"]), status_before);
}

#[test]
fn s4d_ac2_changed_files_need_matching_confirmation() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let env = env(&scratch);
    let made = env.create(&project, "Fix cart total");
    let wt = PathBuf::from(&made.path);

    fs::write(wt.join("hello.txt"), "changed\n").unwrap(); // modified, tracked
    fs::write(wt.join("staged.txt"), "staged\n").unwrap();
    git(&wt, &["add", "staged.txt"]); // staged, new
    fs::create_dir_all(wt.join("notes")).unwrap();
    fs::write(wt.join("notes").join("untracked.txt"), "loose\n").unwrap(); // untracked

    let verdict = env.check(&made.path).expect("check");
    assert_eq!(verdict.blocked_reason, None);
    assert_eq!(verdict.changed_files, 3);

    for wrong in [0u32, 2, 4] {
        let err = env
            .remove(&made.path, wrong)
            .expect_err("a wrong confirmation must be refused");
        assert_eq!(err.code, ErrorCode::BadRequest, "confirmed {wrong}");
        assert!(
            wt.is_dir(),
            "nothing may be deleted after confirming {wrong}"
        );
        assert_eq!(
            fs::read_to_string(wt.join("hello.txt")).unwrap(),
            "changed\n"
        );
        assert!(wt.join("staged.txt").is_file());
        assert!(wt.join("notes").join("untracked.txt").is_file());
        assert!(worktree_listed(&project, &made.path));
        assert!(branch_exists(&project, &made.branch));
    }

    let removed = env
        .remove(&made.path, 3)
        .expect("exact confirmation deletes");
    assert!(!wt.exists());
    assert!(!worktree_listed(&project, &made.path));
    assert!(removed.branch_deleted, "branch had no commits of its own");
    assert!(!branch_exists(&project, &made.branch));
}

#[test]
fn s4d_ac2_unmerged_branch_kept_and_reported() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let env = env(&scratch);
    let made = env.create(&project, "Fix cart total");
    let wt = PathBuf::from(&made.path);

    fs::write(wt.join("feature.txt"), "feature\n").unwrap();
    git(&wt, &["add", "feature.txt"]);
    git(&wt, &["commit", "-q", "-m", "feature"]);

    let verdict = env.check(&made.path).expect("check");
    assert_eq!(verdict.blocked_reason, None);
    assert_eq!(verdict.changed_files, 0);
    assert!(!verdict.branch_merged, "the branch has a commit main lacks");
    assert_eq!(verdict.branch.as_deref(), Some(made.branch.as_str()));

    let removed = env.remove(&made.path, 0).expect("remove");

    assert!(!wt.exists(), "the folder goes even when the branch stays");
    assert!(!worktree_listed(&project, &made.path));
    assert!(
        branch_exists(&project, &made.branch),
        "an unmerged branch holds the committed work and must stay"
    );
    assert!(!removed.branch_deleted);
    assert_eq!(removed.branch.as_deref(), Some(made.branch.as_str()));
    assert!(
        removed
            .branch_kept_reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty()),
        "the user must be told why the branch was kept: {removed:?}"
    );
}

#[test]
fn s4d_ac3_protected_targets_blocked() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let env = env(&scratch);

    // The user home, made a real worktree of the project so that the home rule is the only
    // rule that can refuse it ("empty folder" is accepted by `git worktree add`).
    let home = scratch.home();
    git(
        &project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "at-home",
            &home.to_string_lossy(),
        ],
    );
    fs::write(home.join("precious.txt"), "do not delete\n").unwrap();

    // A worktree folder that holds another registered worktree inside it.
    let outer = env.create(&project, "Outer task");
    let nested = Path::new(&outer.path).join("nested");
    git(
        &project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "nested",
            &nested.to_string_lossy(),
        ],
    );
    fs::write(nested.join("inner.txt"), "inner work\n").unwrap();

    // A plain folder that is not a worktree at all.
    let plain = scratch.base.join("plain");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("note.txt"), "not a worktree\n").unwrap();

    let drive_root = if cfg!(windows) { r"C:\" } else { "/" };
    let main_before = files_of(&project);

    let cases: Vec<(&str, String, &str)> = vec![
        (
            "main folder",
            project.to_string_lossy().into_owned(),
            "main",
        ),
        ("home folder", home.to_string_lossy().into_owned(), "home"),
        ("drive root", drive_root.to_string(), "drive"),
        (
            "holds another worktree",
            outer.path.clone(),
            "another worktree",
        ),
        (
            "plain folder",
            plain.to_string_lossy().into_owned(),
            "not a worktree",
        ),
    ];
    for (label, path, keyword) in cases {
        let verdict = env
            .check(&path)
            .unwrap_or_else(|e| panic!("{label}: check: {e}"));
        blocked_with(&verdict, keyword);
        let err = env
            .remove(&path, verdict.changed_files)
            .expect_err(&format!("{label}: remove must be refused"));
        assert_eq!(err.code, ErrorCode::BadRequest, "{label}");
    }

    assert_eq!(files_of(&project), main_before, "main folder touched");
    assert!(project.join(".git").exists());
    assert!(home.join("precious.txt").is_file(), "home folder touched");
    assert!(Path::new(&outer.path).is_dir());
    assert!(
        nested.join("inner.txt").is_file(),
        "nested worktree touched"
    );
    assert!(plain.join("note.txt").is_file());
    assert!(Path::new(drive_root).exists());
    assert!(branch_exists(&project, "at-home"));
    assert!(branch_exists(&project, "nested"));
    assert!(worktree_listed(&project, &outer.path));
}

#[test]
fn s4d_ac6_agent_stores_unchanged_after_delete() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let claude = scratch.home().join(".claude").join("projects").join("x");
    let codex = scratch.home().join(".codex").join("sessions");
    fs::create_dir_all(&claude).unwrap();
    fs::create_dir_all(&codex).unwrap();
    fs::write(claude.join("session.jsonl"), "{\"a\":1}\n").unwrap();
    fs::write(codex.join("y.jsonl"), "{\"b\":2}\n").unwrap();
    let env = env(&scratch);
    let stores = [
        scratch.home().join(".claude"),
        scratch.home().join(".codex"),
    ];

    let made = env.create(&project, "Fix cart total");
    // Real work to delete, so the removal does more than drop an empty folder.
    fs::write(Path::new(&made.path).join("draft.txt"), "draft\n").unwrap();
    let verdict = env.check(&made.path).expect("check");
    assert_eq!(verdict.changed_files, 1);

    let before = stamps(&stores);
    assert!(before.len() >= 6, "fixture should list folders and files");
    env.remove(&made.path, 1).expect("remove");
    assert!(!Path::new(&made.path).exists());

    assert_eq!(stamps(&stores), before, "agent stores changed");
    assert_eq!(
        fs::read_to_string(claude.join("session.jsonl")).unwrap(),
        "{\"a\":1}\n"
    );
    assert_eq!(
        fs::read_to_string(codex.join("y.jsonl")).unwrap(),
        "{\"b\":2}\n"
    );
}

#[test]
fn s4d_ac1_link_into_main_project_not_followed() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    fs::create_dir_all(project.join("src").join("deep")).unwrap();
    fs::write(
        project.join("src").join("deep").join("inner.txt"),
        "inner\n",
    )
    .unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-q", "-m", "more files"]);
    exclude(&project, &["linked"]);
    let env = env(&scratch);

    let made = env.create(&project, "Fix cart total");
    let wt = PathBuf::from(&made.path);
    let target = project.join("src");
    make_dir_link(&wt.join("linked"), &target);
    assert!(
        wt.join("linked").join("lib.txt").is_file(),
        "the link must reach the main project's folder"
    );
    let main_before = files_of(&project);
    let target_before = files_of(&target);

    let verdict = env.check(&made.path).expect("check");
    assert_eq!(verdict.blocked_reason, None);
    assert_eq!(verdict.changed_files, 0, "an ignored link is not a change");

    env.remove(&made.path, 0).expect("remove");

    assert!(!wt.exists(), "the worktree folder must be gone");
    assert!(
        !worktree_listed(&project, &made.path),
        "git must no longer list the worktree"
    );
    assert_eq!(files_of(&target), target_before, "link target was touched");
    assert!(target.join("lib.txt").is_file());
    assert!(target.join("deep").join("inner.txt").is_file());
    assert_eq!(files_of(&project), main_before, "main folder changed");
}

#[test]
fn s4d_ac5_running_agent_blocks_delete() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let home_dir = scratch.home();
    fs::create_dir_all(home_dir.join(".claude")).unwrap();
    let history = home_dir.join(".claude").join("fake-transcript");
    fs::write(&history, "earlier line\n").unwrap();

    let fake = Arc::new(Fake {
        starts: Default::default(),
        cwd: project.clone(),
        prompts: Default::default(),
        attaches: Default::default(),
        detaches: Default::default(),
        shutdowns: Default::default(),
        background: Default::default(),
        authenticated: Arc::new(true.into()),
        history_path: history,
        reads: Default::default(),
        option_reads: Default::default(),
        items: Default::default(),
        rolled_back: Default::default(),
    });
    let home = Home::open(scratch.state(), home_dir).unwrap();
    let token = home.local_token();
    let registry = Registry::new([fake.clone() as Arc<dyn Agent>]).unwrap();
    let core = Core::new(home, registry);

    let made = run(core.create_worktree(WorktreeCreateParams {
        cwd: project.to_string_lossy().into_owned(),
        title: "Fix cart total".into(),
    }))
    .expect("create worktree");
    let wt = PathBuf::from(&made.path);

    run(async {
        let server = Server::bind(core.clone(), Some(0)).await.unwrap();
        let addr = server.address();
        let (stop, shutdown) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(server.serve(async {
            let _ = shutdown.await;
        }));

        let outcome = tokio::time::timeout(Duration::from_secs(90), async {
            let origin = format!("http://{addr}");
            let session = local_session(addr, &origin, &token).await;
            let mut client = Client::connect(addr, &session, &origin).await;
            client.call("app.hello", hello()).await;
            let started = client
                .call(
                    "threads.start",
                    json!({
                        "agentId": "fake",
                        "cwd": made.path,
                        "content": [{"type": "text", "text": "Reply with one word"}],
                        "options": {}
                    }),
                )
                .await;
            let id = started["thread"]["id"].as_str().unwrap().to_owned();
            assert_eq!(fake.starts.load(Ordering::Relaxed), 1);

            let verdict = check(&core, &made.path).await.expect("check");
            blocked_with(&verdict, "running");
            let err = remove(&core, &made.path, verdict.changed_files)
                .await
                .expect_err("an agent is running in it, so delete must be refused");
            assert_eq!(err.code, ErrorCode::BadRequest);
            assert!(wt.is_dir(), "the folder must survive while the agent runs");
            assert!(worktree_listed(&project, &made.path));

            // The fake agent waits for a permission answer; answering ends its turn, and the
            // session is released once the user closes the thread.
            client
                .call(
                    "threads.respond",
                    json!({
                        "threadId": id,
                        "requestId": "permission",
                        "resolution": {"type": "selected", "optionId": "allow"}
                    }),
                )
                .await;
            let mut detached = false;
            for _ in 0..100 {
                let reply = client
                    .request("threads.detach", json!({"threadId": id, "force": true}))
                    .await;
                if reply["error"].is_null() {
                    detached = true;
                    break;
                }
                assert_eq!(reply["error"]["code"], "busy", "{reply}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(detached, "the session could not be released");
            let mut last = verdict;
            for _ in 0..100 {
                last = check(&core, &made.path).await.expect("check after detach");
                if last.blocked_reason.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(
                last.blocked_reason, None,
                "once the session has ended the worktree can be deleted"
            );
            remove(&core, &made.path, last.changed_files)
                .await
                .expect("remove after the agent stopped");
        })
        .await;

        let _ = stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(15), serving).await;
        outcome.expect("test timed out");
    });

    assert!(!wt.exists(), "worktree folder must be gone at the end");
    assert!(!worktree_listed(&project, &made.path));
    drop(core);
}

fn hello() -> Value {
    json!({"clientName": "e2e", "protocolVersion": 1})
}

async fn local_session(addr: SocketAddr, origin: &str, token: &str) -> String {
    let body = json!({"token": token}).to_string();
    let request = format!(
        "POST /api/auth/local HTTP/1.1\r\nConnection: close\r\nHost: {addr}\r\nOrigin: {origin}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut data = Vec::new();
    socket.read_to_end(&mut data).await.unwrap();
    let data = String::from_utf8(data).unwrap();
    let (head, body) = data.split_once("\r\n\r\n").unwrap();
    assert!(head.split_whitespace().nth(1) == Some("200"), "{head}");
    let parsed: Value = serde_json::from_str(body).unwrap();
    parsed["session"].as_str().unwrap().to_owned()
}

struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    events: VecDeque<Value>,
    session: String,
}

impl Client {
    async fn connect(addr: SocketAddr, session: &str, origin: &str) -> Self {
        let mut request = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", HeaderValue::from_str(origin).unwrap());
        let (socket, _) = connect_async(request).await.unwrap();
        Self {
            socket,
            next_id: 0,
            events: VecDeque::new(),
            session: session.into(),
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame["error"].is_null(), "{method}: {frame}");
        frame["result"].clone()
    }

    async fn request(&mut self, method: &str, mut params: Value) -> Value {
        if method == "app.hello" {
            params["session"] = json!(self.session);
        }
        self.next_id += 1;
        let id = self.next_id;
        self.socket
            .send(Message::Text(
                json!({"id": id, "method": method, "params": params})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = self.socket.next().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if frame["id"] == id {
                return frame;
            }
            self.events.push_back(frame);
        }
    }
}

#[test]
fn s4d_ac1_other_worktree_on_a_missing_drive_keeps_its_record() {
    let scratch = Scratch::new();
    let project = make_repo(&scratch);
    let env = env(&scratch);
    let gone = env.create(&project, "Fix cart total");
    let away = env.create(&project, "Kept elsewhere");
    // Moving the folder stands in for a drive that is unplugged right now.
    let parked = scratch_sibling(&away.path);
    fs::rename(&away.path, &parked).unwrap();

    let removed = env.remove(&gone.path, 0).expect("remove");

    assert!(removed.branch_deleted);
    assert!(!Path::new(&gone.path).exists());
    fs::rename(&parked, &away.path).unwrap();
    let listed = git(&project, &["worktree", "list", "--porcelain"]);
    assert!(
        listed.contains(&format!("branch refs/heads/{}", away.branch)),
        "the other worktree lost its record: {listed}"
    );
}

fn scratch_sibling(path: &str) -> PathBuf {
    let path = Path::new(path);
    path.with_file_name(format!(
        "{}-parked",
        path.file_name().unwrap().to_string_lossy()
    ))
}
