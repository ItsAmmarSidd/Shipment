//! Standing "inject nothing" test (S1b-AC5, product rule 1 and rule 2).
//!
//! A fake agent for each adapter records everything Shipment gives it: the launch arguments, the
//! environment it receives and every line on its input. The tests compare that record with an explicit
//! allow-list. A new argument, variable, field or message makes a test fail until a person has looked
//! at it and written it into the list with a reason.
//!
//! What is covered: the three adapters on their own; the Core as the app drives it (start a chat,
//! second message, release the agent, resume with a new message); the options a user picks (model,
//! mode, thinking level) at start and again after a resume; the exact launch of every built-in agent
//! preset as `Registry::from_settings` builds it; the project folder (planted CLAUDE.md, AGENTS.md,
//! .mcp.json and similar files must stay byte for byte and keep their times); the agents' own
//! folders in a scratch home.
//!
//! What is NOT covered (each could still inject something and needs its own test later):
//! - restart of the app on the same home (the stand-ins write no history, so a second Core has no
//!   thread to resume);
//! - a message sent in the middle of a turn, queued messages, fork, "edit from here", rewind;
//! - images and files in a message, and `@` mentions;
//! - side questions and slash commands;
//! - special cases of single presets beyond their launch (Kiro permission presets, Devin and
//!   Antigravity history readers, quota commands, custom ACP agents from settings);
//! - the agents' own SQLite and database files;
//! - text built in the web screen before it reaches the Core (the Core is driven with the text as the
//!   screen would send it, so a prefix added by the screen itself is not seen here);
//! - live agents: all agents here are stand-ins, so what a real agent does with its own config files
//!   is outside this test.
//!
//! The test binary is its own fake agent, as in the adapter crates. It has no libtest harness, so it
//! does its own name filter: `cargo test -p verre-core --all-features --test inject_nothing -- <name>`.
//! It needs the `claude`, `codex` and `acp` features; CI builds with `--all-features`.

use std::{
    collections::{BTreeMap, VecDeque},
    env, fs,
    io::{BufRead, Write},
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};
use verre_agent_acp::{AcpAgent, SpawnSpec as AcpSpawnSpec};
use verre_agent_api::{process::SpawnSpec, Agent, SessionEvent, StartRequest};
use verre_agent_claude::ClaudeAgent;
use verre_agent_codex::CodexAgent;
use verre_core::{home::Home, registry::Registry, server::Server, Core};
use verre_proto::{ContentBlock, ItemKind};

/// Quotes, backslashes, markup characters, a line break, a tab, accents, CJK and an emoji with a
/// skin-tone modifier, with spaces at both ends. The marker is unique so that "exactly once" can be
/// counted in the raw bytes the agent received.
const FIRST: &str = "  \"q\" 'a' `b` \\n \\\\ <&>\r\nline two\tTAB caf\u{e9} na\u{ef}ve \u{65e5}\u{672c}\u{8a9e} \u{1f44b}\u{1f3fd} MARKER-ONE-5b1f  ";
const SECOND: &str = "second \u{201c}message\u{201d} \u{e9}\u{1f680} MARKER-TWO-9c3d";
const CAPTURE: &str = "INJECT_NOTHING_CAPTURE";

type Test = (&'static str, fn());

/// The name this process was started under, without folder or extension, in lower case.
fn program_name() -> String {
    env::args()
        .next()
        .and_then(|program| {
            Path::new(&program)
                .file_stem()
                .map(|name| name.to_string_lossy().to_lowercase())
        })
        .unwrap_or_default()
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    // Started under an agent's own program name from the scratch PATH (the launch test): the name
    // says which agent to play, because the arguments are what that test is checking.
    if env::var_os(CAPTURE).is_some() && !program_name().starts_with("inject_nothing") {
        if args == ["--version"] {
            println!("1.0.0");
            return ExitCode::SUCCESS;
        }
        match program_name().as_str() {
            "claude" => fake_claude(),
            "codex" => fake_codex(),
            _ => fake_acp(),
        }
        return ExitCode::SUCCESS;
    }
    // The same executable plays all three agents.
    if args.first().is_some_and(|arg| arg == "-p") {
        fake_claude();
        return ExitCode::SUCCESS;
    }
    if args.first().is_some_and(|arg| arg == "app-server") {
        fake_codex();
        return ExitCode::SUCCESS;
    }
    if args.first().is_some_and(|arg| arg == "--agent") {
        fake_acp();
        return ExitCode::SUCCESS;
    }
    // Any other launch by Shipment must never fall through and run the tests again inside a test.
    // Only the version question is expected; anything else is recorded as an extra agent process,
    // which fails the test that counts them.
    if env::var_os(CAPTURE).is_some() {
        if args == ["--version"] {
            println!("1.0.0");
            return ExitCode::SUCCESS;
        }
        record_start();
        return ExitCode::FAILURE;
    }
    let tests: [Test; 8] = [
        (
            "s1b_ac5_claude_adapter_sends_only_user_text",
            claude_adapter_sends_only_user_text,
        ),
        (
            "s1b_ac5_codex_adapter_sends_only_user_text",
            codex_adapter_sends_only_user_text,
        ),
        (
            "s1b_ac5_acp_adapter_sends_only_user_text",
            acp_adapter_sends_only_user_text,
        ),
        (
            "s1b_ac5_core_passes_only_user_text",
            core_passes_only_user_text,
        ),
        (
            "s1b_ac5_resumed_chat_gets_only_the_new_text",
            resumed_chat_gets_only_the_new_text,
        ),
        (
            "s1b_ac5_picked_options_reach_the_agent_only_as_its_own_switches",
            picked_options_reach_the_agent_only_as_its_own_switches,
        ),
        (
            "s1b_ac5_every_built_in_agent_has_the_approved_launch",
            every_built_in_agent_has_the_approved_launch,
        ),
        (
            "s1b_ac5_vendor_folders_unchanged_in_scratch_home",
            vendor_folders_unchanged_in_scratch_home,
        ),
    ];
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--ignored") {
        return ExitCode::SUCCESS;
    }
    let filters: Vec<&String> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    let (mut ran, mut failed) = (0, 0);
    for (name, run) in tests {
        if !filters.is_empty() && !filters.iter().any(|filter| name.contains(filter.as_str())) {
            continue;
        }
        ran += 1;
        match catch_unwind(AssertUnwindSafe(run)) {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED");
                failed += 1;
            }
        }
    }
    let good = failed == 0 && ran > 0;
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if good { "ok" } else { "FAILED" },
        ran - failed
    );
    if good {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// ----------------------------------------------------------------------------------------------
// Recording
// ----------------------------------------------------------------------------------------------

/// What a fake agent saw, read back from its capture file.
#[derive(Default)]
struct Seen {
    args: Vec<String>,
    env: BTreeMap<String, String>,
    lines: Vec<String>,
}

/// A fake agent appends one JSON record per fact to the file named in `INJECT_NOTHING_CAPTURE`.
fn record(kind: &str, value: Value) {
    let path = env::var_os(CAPTURE).expect("the capture file is named in the environment");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    // One string, one write: processes that run at the same time never mix their lines.
    let line = format!(
        "{}\n",
        json!({"kind": kind, "pid": std::process::id(), "value": value})
    );
    file.write_all(line.as_bytes()).unwrap();
}

fn parent_env() -> BTreeMap<String, String> {
    env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn record_start() {
    record("args", json!(env::args().skip(1).collect::<Vec<_>>()));
    record("env", json!(parent_env()));
}

/// One `Seen` per agent process, in start order. Processes that run at the same time write to the
/// same file, so each record carries the process id.
fn read_processes(path: &Path) -> Vec<Seen> {
    let mut order: Vec<u64> = Vec::new();
    let mut by_pid: BTreeMap<u64, String> = BTreeMap::new();
    for line in fs::read_to_string(path).unwrap().lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let pid = row["pid"].as_u64().unwrap();
        if !order.contains(&pid) {
            order.push(pid);
        }
        let text = by_pid.entry(pid).or_default();
        text.push_str(line);
        text.push('\n');
    }
    order
        .iter()
        .map(|pid| parse_capture(&by_pid[pid]))
        .collect()
}

fn read_capture(path: &Path) -> Seen {
    parse_capture(&fs::read_to_string(path).unwrap())
}

fn parse_capture(text: &str) -> Seen {
    let mut seen = Seen::default();
    for line in text.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let value = row["value"].clone();
        match row["kind"].as_str().unwrap() {
            "args" => {
                seen.args = value
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap().to_owned())
                    .collect();
            }
            "env" => {
                seen.env = value
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
                    .collect();
            }
            "line" => seen.lines.push(value.as_str().unwrap().to_owned()),
            other => panic!("unknown capture record {other}"),
        }
    }
    seen
}

/// Variables the agent has that Shipment's own process did not have, or has with another value.
/// Names are compared in upper case on Windows, where they are case-insensitive. A variable that
/// Shipment took away from the agent fails the test as well.
fn added_env(
    parent: &BTreeMap<String, String>,
    child: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let fold = |name: &String| {
        if cfg!(windows) {
            name.to_uppercase()
        } else {
            name.clone()
        }
    };
    let visible = |map: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        map.iter()
            .filter(|(name, _)| !name.starts_with('='))
            .map(|(name, value)| (fold(name), value.clone()))
            .collect()
    };
    let (parent, child) = (visible(parent), visible(child));
    let removed: Vec<_> = parent
        .keys()
        .filter(|name| !child.contains_key(*name))
        .collect();
    assert!(
        removed.is_empty(),
        "Shipment removed variables from the agent's environment: {removed:?}"
    );
    child
        .into_iter()
        .filter(|(name, value)| parent.get(name) != Some(value))
        .collect()
}

/// What differs between the runs a check looks at.
#[derive(Clone, Copy)]
struct Flags {
    /// The capture variable was added by the agent spec (the adapter tests and the Core tests). The
    /// launch test sets it in its own environment, so there it is not an addition.
    capture_added: bool,
    /// The run was started with the options of `picked_options()` (model, mode, thinking level).
    picked: bool,
}

const PLAIN: Flags = Flags {
    capture_added: true,
    picked: false,
};

/// The variables Shipment added for the agent: names and values, nothing more and nothing less.
/// A value of `None` is not compared (the capture path differs on every run).
fn assert_added_env(
    added: &BTreeMap<String, String>,
    expected: &[(&str, Option<&str>)],
    flags: Flags,
) {
    let fold = |name: &str| {
        if cfg!(windows) {
            name.to_uppercase()
        } else {
            name.to_owned()
        }
    };
    let mut want: BTreeMap<String, Option<&str>> = expected
        .iter()
        .map(|(name, value)| (fold(name), *value))
        .collect();
    if flags.capture_added {
        want.insert(fold(CAPTURE), None);
    }
    let have: BTreeMap<String, &str> = added
        .iter()
        .map(|(name, value)| (fold(name), value.as_str()))
        .collect();
    assert_eq!(
        have.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>(),
        "variables added to the agent are not on the allow-list: {added:?}"
    );
    for (name, value) in &want {
        if let Some(value) = value {
            assert_eq!(have[name], *value, "value of the added variable {name}");
        }
    }
}

/// Each user message is in the agent's input exactly once, in no argument or variable, and nothing of
/// the first message comes back with the second (no replayed history).
fn assert_user_text_once(seen: &Seen) {
    let launch = format!(
        "{}\n{}",
        seen.args.join("\n"),
        seen.env.values().cloned().collect::<Vec<_>>().join("\n")
    );
    assert!(
        !launch.contains("MARKER-"),
        "user text leaked into the launch"
    );
    let input = seen.lines.join("\n");
    for marker in ["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"] {
        assert_eq!(
            input.matches(marker).count(),
            1,
            "{marker} must reach the agent exactly once"
        );
    }
    let second: Vec<_> = seen
        .lines
        .iter()
        .filter(|line| line.contains("MARKER-TWO-9c3d"))
        .collect();
    assert_eq!(second.len(), 1);
    assert!(
        !second[0].contains("MARKER-ONE"),
        "the first message was replayed with the second"
    );
}

/// Across every agent process: each marker reaches the agent exactly once, and a line that carries
/// one message carries nothing of another (so a resumed chat does not replay old text).
fn assert_markers_once(processes: &[&Seen], markers: &[&str]) {
    let lines: Vec<&String> = processes.iter().flat_map(|seen| &seen.lines).collect();
    for marker in markers {
        assert_eq!(
            lines.iter().filter(|line| line.contains(marker)).count(),
            1,
            "{marker} must reach an agent exactly once"
        );
    }
    for line in lines {
        let carried = markers
            .iter()
            .filter(|marker| line.contains(*marker))
            .count();
        assert!(carried <= 1, "a line carries more than one message: {line}");
    }
    for seen in processes {
        let launch = format!(
            "{}\n{}",
            seen.args.join("\n"),
            seen.env.values().cloned().collect::<Vec<_>>().join("\n")
        );
        assert!(
            !launch.contains("MARKER-"),
            "user text leaked into the launch"
        );
    }
}

/// A second net that does not depend on field names: no launch argument or added variable may talk
/// about prompts, tools, skills or MCP. The allow-lists are the real guard.
fn assert_no_injection_words(args: &[String], added: &BTreeMap<String, String>) {
    let launch =
        format!("{} {:?}", args.join(" "), added.keys().collect::<Vec<_>>()).to_lowercase();
    for word in [
        "system-prompt",
        "append-system",
        "developer",
        "instruction",
        "mcp",
        "agents",
        "plugin",
        "tools",
        "settings",
        "skill",
    ] {
        assert!(
            !launch.contains(word),
            "the launch mentions `{word}`: {launch}"
        );
    }
}

// ----------------------------------------------------------------------------------------------
// Set-up
// ----------------------------------------------------------------------------------------------

struct Scratch {
    root: tempfile::TempDir,
    home: PathBuf,
    capture: PathBuf,
}

/// A throw-away home and a capture file. The real home is never named: every variable that could lead
/// to it is pointed at the scratch folder for the rest of the process.
fn scratch(label: &str) -> Scratch {
    let root = tempfile::Builder::new()
        .prefix(&format!("inject-nothing-{label}-"))
        .tempdir()
        .unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    env::set_var("USERPROFILE", &home);
    env::set_var("HOME", &home);
    env::set_var("VERRE_HOME", home.join(".verre"));
    for name in [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING",
        // The tool that runs this test may set it itself; the test must see what Shipment adds.
        "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
    ] {
        env::remove_var(name);
    }
    let capture = root.path().join("capture.jsonl");
    Scratch {
        root,
        home,
        capture,
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn spec_with_capture(scratch: &Scratch) -> SpawnSpec {
    let mut spec = SpawnSpec::new(env::current_exe().unwrap());
    spec.env
        .insert(CAPTURE.into(), scratch.capture.clone().into_os_string());
    spec
}

fn acp_agent(scratch: &Scratch) -> AcpAgent {
    let mut spec = AcpSpawnSpec::new(env::current_exe().unwrap());
    spec.args = vec!["--agent".into()];
    spec.env
        .insert(CAPTURE.into(), scratch.capture.clone().into_os_string());
    AcpAgent::new("inject", "Inject", spec)
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

fn request(cwd: &Path) -> StartRequest {
    StartRequest {
        cwd: cwd.to_path_buf(),
        content: vec![text(FIRST)],
        options: BTreeMap::new(),
    }
}

async fn turn_end(events: &mut mpsc::UnboundedReceiver<SessionEvent>) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("the fake agent answered")
            .expect("the session stayed open");
        assert!(!matches!(event, SessionEvent::Closed { .. }), "{event:?}");
        if let SessionEvent::Item(item) = &event {
            if matches!(item.kind, ItemKind::TurnEnd { .. }) {
                return;
            }
        }
    }
}

/// A full session as a user has it: start with the first message, a second message, then stop.
async fn converse(agent: &dyn Agent, cwd: &Path) {
    let (sink, mut events) = mpsc::unbounded_channel();
    let session = agent.start(request(cwd), sink).await.unwrap();
    turn_end(&mut events).await;
    session.send(vec![text(SECOND)]).await.unwrap();
    turn_end(&mut events).await;
    session.detach().await;
    agent.shutdown().await;
}

fn expect_keys(value: &Value, keys: &[&str], what: &str) {
    let mut have: Vec<_> = value
        .as_object()
        .unwrap_or_else(|| panic!("{what} is not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    have.sort_unstable();
    let mut want = keys.to_vec();
    want.sort_unstable();
    assert_eq!(
        have, want,
        "{what} has fields that are not on the allow-list: {value}"
    );
}

fn rows(seen: &Seen) -> Vec<Value> {
    seen.lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// ----------------------------------------------------------------------------------------------
// Claude
// ----------------------------------------------------------------------------------------------

fn fake_claude() {
    record_start();
    let emit = |row: Value| {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{row}").unwrap();
        out.flush().unwrap();
    };
    let mut turn = 0;
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        record("line", json!(line));
        let row: Value = serde_json::from_str(&line).unwrap();
        match row["type"].as_str().unwrap_or_default() {
            "control_request" => emit(json!({"type":"control_response","response":{
                "subtype":"success","request_id":row["request_id"],
                "response":{"models":[],"commands":[],"claude_code_version":"test",
                    "current_permission_mode":"default"}
            }})),
            "user" => {
                turn += 1;
                emit(row);
                emit(
                    json!({"type":"assistant","uuid":format!("answer-{}-{turn}", std::process::id()),
                    "parent_tool_use_id":null,
                    "message":{"id":format!("message-{}-{turn}", std::process::id()),"content":[{"type":"text","text":"ok"}]}}),
                );
                emit(
                    json!({"type":"result","uuid":format!("result-{}-{turn}", std::process::id()),"subtype":"success",
                    "duration_ms":1,"usage":{"input_tokens":1,"output_tokens":1}}),
                );
            }
            _ => {}
        }
    }
}

/// The launch arguments Shipment gives Claude Code, in order, each with the reason it is allowed.
/// None carries a prompt, skill, tool, MCP server or user text. A generated session id follows
/// `--session-id` and nothing follows that.
const CLAUDE_ARGS: &[(&str, &str)] = &[
    ("-p", "non-interactive mode: the way to drive it over stdin"),
    ("--input-format", "transport: how messages arrive"),
    ("stream-json", "transport"),
    ("--output-format", "transport: how events leave"),
    ("stream-json", "transport"),
    ("--verbose", "transport: stream-json needs it"),
    (
        "--include-partial-messages",
        "transport: live text for the screen",
    ),
    (
        "--permission-prompts",
        "approvals are asked of the user in Shipment",
    ),
    ("host", "approvals are asked of the user in Shipment"),
    (
        "--permission-prompt-tool=stdio",
        "approvals are asked of the user in Shipment",
    ),
    (
        "--allow-dangerously-skip-permissions",
        "PERMISSION-BYPASS: makes bypass mode selectable; slice M1-P5 deals with it",
    ),
    (
        "--include-hook-events",
        "transport: shows the agent's own hook events",
    ),
    (
        "--replay-user-messages",
        "transport: the agent echoes the user's own message",
    ),
    (
        "--forward-subagent-text",
        "transport: shows the agent's own subagent text",
    ),
    (
        "--session-id",
        "session identity: a generated id, not content",
    ),
];

/// Variables Shipment adds for Claude Code: name, value, reason. (The capture variable that the tests
/// add themselves is added by `assert_added_env`.)
const CLAUDE_ENV: &[(&str, Option<&str>, &str)] = &[(
    "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
    Some("true"),
    "FILE-CHECKPOINTING switch so that rewinding files works; not content",
)];

/// The arguments Shipment appends after the session id when the user picked options, in the order
/// it appends them (the options are kept in a map sorted by name: effort, mode, model). Written by
/// hand from the Claude Code switches; the values are the ones `picked_options()` returns.
const CLAUDE_PICKED_ARGS: [&str; 6] = [
    "--effort",
    "high",
    "--permission-mode",
    "plan",
    "--model",
    "sonnet",
];

fn claude_adapter_sends_only_user_text() {
    let scratch = scratch("claude");
    let before = parent_env();
    let seen = runtime().block_on(async {
        let projects = scratch.home.join(".claude").join("projects");
        let agent = ClaudeAgent::from_spec(Some(spec_with_capture(&scratch)), projects);
        converse(&agent, scratch.root.path()).await;
        read_capture(&scratch.capture)
    });

    check_claude(&seen, &before, PLAIN, None, &[FIRST, SECOND]);
    assert_user_text_once(&seen);
}

/// Everything one Claude process was given. `resume` is the native id when Shipment resumed an
/// existing chat instead of starting a new one. Returns the session id.
fn check_claude(
    seen: &Seen,
    before: &BTreeMap<String, String>,
    flags: Flags,
    resume: Option<&str>,
    texts: &[&str],
) -> String {
    // The last allow-list entry is `--session-id`; a resumed chat has `--resume <id>` there.
    let allowed: Vec<&str> = CLAUDE_ARGS.iter().map(|(arg, _)| *arg).collect();
    let fixed = allowed.len() - 1;
    let picked = if flags.picked {
        CLAUDE_PICKED_ARGS.len()
    } else {
        0
    };
    assert_eq!(
        seen.args.len(),
        fixed + 2 + picked,
        "an extra or missing launch argument: {:?}",
        seen.args
    );
    assert_eq!(
        seen.args[..fixed],
        allowed[..fixed],
        "the launch arguments are not the allow-list"
    );
    if flags.picked {
        assert_eq!(
            seen.args[fixed + 2..],
            CLAUDE_PICKED_ARGS,
            "the picked options are not the only addition"
        );
    }
    let session_id = seen.args[fixed + 1].clone();
    match resume {
        None => {
            assert_eq!(seen.args[fixed], "--session-id");
            assert!(
                session_id.len() == 36
                    && session_id
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() || c == '-'),
                "the session id is a generated uuid, got {session_id}"
            );
        }
        Some(id) => {
            assert_eq!(seen.args[fixed], "--resume", "native resume call");
            assert_eq!(session_id, id);
        }
    }

    let added = added_env(before, &seen.env);
    let want: Vec<(&str, Option<&str>)> = CLAUDE_ENV
        .iter()
        .map(|(name, value, _)| (*name, *value))
        .collect();
    assert_added_env(&added, &want, flags);

    let rows = rows(seen);
    assert_eq!(
        rows.len(),
        1 + texts.len(),
        "unexpected lines on the agent's input: {:#?}",
        seen.lines
    );
    expect_keys(
        &rows[0],
        &["type", "request_id", "request"],
        "initialize line",
    );
    assert_eq!(rows[0]["type"], "control_request");
    assert_eq!(rows[0]["request"], json!({"subtype": "initialize"}));
    for (row, sent) in rows[1..].iter().zip(texts) {
        expect_keys(
            row,
            &[
                "type",
                "uuid",
                "session_id",
                "parent_tool_use_id",
                "message",
            ],
            "user line",
        );
        assert_eq!(row["type"], "user");
        assert!(row["uuid"].is_string());
        assert_eq!(row["session_id"], session_id.as_str());
        assert!(row["parent_tool_use_id"].is_null());
        assert_eq!(
            row["message"],
            json!({"role": "user", "content": [{"type": "text", "text": sent}]}),
            "the user's text must arrive byte for byte as the only content"
        );
    }
    assert_no_injection_words(&seen.args, &added);
    session_id
}

// ----------------------------------------------------------------------------------------------
// Codex
// ----------------------------------------------------------------------------------------------

fn fake_codex() {
    record_start();
    let mut out = std::io::stdout().lock();
    let mut send = |row: Value| {
        writeln!(out, "{row}").unwrap();
        out.flush().unwrap();
    };
    let mut turns = 0;
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        record("line", json!(line));
        let row: Value = serde_json::from_str(&line).unwrap();
        if row["id"].is_null() {
            continue;
        }
        let result = match row["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"userAgent": "verre/0.169.0 (Test) fake"}),
            "model/list" => json!({"data": [
                {"id": "fixture", "model": "fixture", "displayName": "Fixture", "isDefault": true,
                    "defaultReasoningEffort": "low", "supportedReasoningEfforts":
                    [{"reasoningEffort": "low"}, {"reasoningEffort": "high"}]},
                {"id": "fixture-b", "model": "fixture-b", "displayName": "Fixture B",
                    "defaultReasoningEffort": "low", "supportedReasoningEfforts":
                    [{"reasoningEffort": "low"}, {"reasoningEffort": "high"}]}]}),
            "collaborationMode/list" => json!({"data": [
                {"name": "Default", "mode": "default"}, {"name": "Plan", "mode": "plan"}]}),
            "permissionProfile/list" => json!({"data": []}),
            "config/read" => json!({"config": {}}),
            "configRequirements/read" => json!({"requirements": {}}),
            "thread/start" | "thread/resume" => json!({"thread": {"id": "thread-1",
                "status": {"type": "idle"}}, "model": "fixture"}),
            "thread/list" => json!({"data": []}),
            "turn/start" => {
                turns += 1;
                let turn = format!("turn-{}-{turns}", std::process::id());
                send(
                    json!({"id": row["id"], "result": {"turn": {"id": turn, "status": "inProgress"}}}),
                );
                send(json!({"method": "turn/started",
                    "params": {"threadId": "thread-1", "turn": {"id": turn}}}));
                send(json!({"method": "turn/completed",
                    "params": {"threadId": "thread-1", "turn": {"id": turn, "status": "completed"}}}));
                continue;
            }
            _ => json!({}),
        };
        send(json!({"id": row["id"], "result": result}));
    }
}

/// What Shipment may say to the Codex app server, per method, with the exact parameters.
/// `picked_first` is true for the first start and first turn of a run that was started with the
/// options of `picked_options()`: the model goes into `thread/start`, and the effort and the
/// collaboration mode (with the model and effort, nothing else) into `turn/start`.
fn codex_allowed(method: &str, params: &Value, cwd: &str, sent: Option<&str>, picked_first: bool) {
    let exactly = |expected: Value| {
        assert_eq!(
            params, &expected,
            "{method} params are not on the allow-list"
        );
    };
    match method {
        "initialize" => {
            expect_keys(params, &["clientInfo", "capabilities"], "initialize params");
            assert_eq!(
                params["clientInfo"],
                json!({"name": "verre", "title": "Verre", "version": env!("CARGO_PKG_VERSION")}),
                "clientInfo is not on the allow-list"
            );
            assert_eq!(params["capabilities"], json!({"experimentalApi": true}));
        }
        "initialized" => assert!(params.is_null(), "initialized carries no parameters"),
        "model/list"
        | "collaborationMode/list"
        | "configRequirements/read"
        | "account/rateLimits/read" => exactly(json!({})),
        // The Core's status read of the account and the config has empty parameters; the catalog read
        // for a thread carries the folder.
        "config/read" if params == &json!({}) => {}
        "account/read" => exactly(json!({"refreshToken": false})),
        "permissionProfile/list" | "config/read" => exactly(json!({"cwd": cwd})),
        "thread/start" if picked_first => exactly(json!({"cwd": cwd, "model": "fixture-b"})),
        "thread/start" => exactly(json!({"cwd": cwd})),
        "turn/start" if picked_first => exactly(json!({
            "threadId": "thread-1",
            "input": [{"type": "text", "text": sent.unwrap(), "text_elements": []}],
            "effort": "high",
            "collaborationMode": {"mode": "plan",
                "settings": {"model": "fixture-b", "reasoning_effort": "high"}}
        })),
        "turn/start" => exactly(json!({
            "threadId": "thread-1",
            "input": [{"type": "text", "text": sent.unwrap(), "text_elements": []}]
        })),
        // The Core lists the agent's own threads to keep its thread list current; no user content.
        "thread/list" => exactly(json!({
            "limit": 50,
            "modelProviders": [],
            "sourceKinds": ["cli", "vscode", "exec", "appServer", "subAgent", "subAgentReview",
                "subAgentCompact", "subAgentThreadSpawn", "subAgentOther", "unknown"],
            "useStateDbOnly": true
        })),
        "thread/resume" => exactly(json!({
            "threadId": "thread-1",
            "excludeTurns": true,
            "initialTurnsPage": {"limit": 1, "itemsView": "notLoaded"}
        })),
        "thread/unsubscribe" => exactly(json!({"threadId": "thread-1"})),
        other => panic!("method {other} sent to Codex is not on the allow-list: {params}"),
    }
}

/// What Shipment sends to a resumed Codex thread to put the picked options back, in order (model
/// first, then mode, then the rest, as the Core does it).
fn codex_picked_updates() -> [Value; 3] {
    [
        json!({"threadId": "thread-1", "model": "fixture-b"}),
        json!({"threadId": "thread-1",
            "collaborationMode": {"mode": "plan", "settings": {"model": "fixture-b"}}}),
        json!({"threadId": "thread-1", "effort": "high"}),
    ]
}

fn codex_adapter_sends_only_user_text() {
    let scratch = scratch("codex");
    let before = parent_env();
    let cwd = scratch.root.path().to_path_buf();
    let seen = runtime().block_on(async {
        let agent = CodexAgent::from_spec(Some(spec_with_capture(&scratch)));
        converse(&agent, &cwd).await;
        read_capture(&scratch.capture)
    });

    check_codex(
        &seen,
        &before,
        PLAIN,
        &cwd.to_string_lossy(),
        false,
        &[FIRST, SECOND],
    );
    assert_user_text_once(&seen);
}

/// Everything one Codex app-server process was given. `resume` is true when Shipment resumed an
/// existing thread (its own native `thread/resume`) instead of starting one.
fn check_codex(
    seen: &Seen,
    before: &BTreeMap<String, String>,
    flags: Flags,
    cwd: &str,
    resume: bool,
    texts: &[&str],
) {
    // The adapter puts `app-server` first; Shipment adds no other argument.
    assert_eq!(
        seen.args,
        ["app-server"],
        "launch arguments are not on the allow-list"
    );
    let added = added_env(before, &seen.env);
    assert_added_env(&added, &[], flags);

    let updates = codex_picked_updates();
    let mut updates_seen = 0;
    let mut turns_seen = 0;
    let mut texts_left = texts.iter();
    let mut methods = Vec::new();
    for row in rows(seen) {
        let method = row["method"]
            .as_str()
            .expect("a request or notification")
            .to_owned();
        let fields: &[&str] = match (row.get("id").is_some(), row.get("params").is_some()) {
            (true, _) => &["id", "method", "params"],
            (false, true) => &["method", "params"],
            (false, false) => &["method"],
        };
        expect_keys(&row, fields, &format!("{method} line"));
        let sent = if method == "turn/start" {
            texts_left.next().copied()
        } else {
            None
        };
        if method == "thread/settings/update" {
            // Only a resumed thread gets its picked options back, one call each, in this order.
            assert!(
                flags.picked && resume && updates_seen < updates.len(),
                "unexpected thread/settings/update: {}",
                row["params"]
            );
            assert_eq!(
                row["params"], updates[updates_seen],
                "thread/settings/update is not on the allow-list"
            );
            updates_seen += 1;
        } else {
            let first_turn = method == "turn/start" && turns_seen == 0;
            if method == "turn/start" {
                turns_seen += 1;
            }
            let picked_first = flags.picked
                && !resume
                && (method == "thread/start" || (method == "turn/start" && first_turn));
            codex_allowed(&method, &row["params"], cwd, sent, picked_first);
        }
        // The Core repeats its status reads (empty parameters, no user content) whenever it
        // refreshes the agent's state, so only the first of each is part of the order.
        let repeat = (method == "config/read" && row["params"] == json!({}))
            || (method == "configRequirements/read" && methods.contains(&method));
        if !repeat {
            methods.push(method);
        }
    }
    // The quota read (empty parameters, no user content) comes after a turn, when the app server
    // reports usage; its position depends on timing, so it is checked above but not in the order.
    // The requirements read has empty parameters and no user content; when it runs depends on whether
    // the Core asked for the agent's status first. It must happen at least once.
    assert!(methods
        .iter()
        .any(|method| method == "configRequirements/read"));
    methods.retain(|method| method != "configRequirements/read");
    methods.retain(|method| {
        !matches!(
            method.as_str(),
            "account/rateLimits/read" | "thread/list" | "account/read"
        )
    });
    let mut expected = vec![
        "initialize",
        "initialized",
        "model/list",
        "collaborationMode/list",
        "permissionProfile/list",
        "config/read",
        if resume {
            "thread/resume"
        } else {
            "thread/start"
        },
    ];
    if flags.picked && resume {
        expected.extend(updates.iter().map(|_| "thread/settings/update"));
    }
    expected.extend(texts.iter().map(|_| "turn/start"));
    assert_eq!(
        methods[..expected.len()],
        expected[..],
        "the conversation changed: {methods:?}"
    );
    assert!(
        methods[expected.len()..]
            .iter()
            .all(|method| method == "thread/unsubscribe"),
        "{methods:?}"
    );
    assert_eq!(texts_left.next(), None, "every message was sent");
    assert_no_injection_words(&seen.args, &added);
}

// ----------------------------------------------------------------------------------------------
// ACP
// ----------------------------------------------------------------------------------------------

/// The options this stand-in offers, all at their defaults: a model, a mode and a thinking level.
fn acp_options() -> Value {
    json!([
        {"id": "model", "name": "Model", "category": "model", "currentValue": "m1",
            "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}]},
        {"id": "mode", "name": "Mode", "category": "mode", "currentValue": "default",
            "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]},
        {"id": "thought_level", "name": "Thinking", "category": "thought_level",
            "currentValue": "low",
            "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}
    ])
}

/// What Shipment sends to put the picked options on an ACP session, in order: model first, then
/// mode, then the rest. Written by hand; the values are the ones `picked_options()` returns.
fn acp_picked_calls() -> [Value; 3] {
    [
        json!({"sessionId": "session-1", "configId": "model", "value": "m2"}),
        json!({"sessionId": "session-1", "configId": "mode", "value": "plan"}),
        json!({"sessionId": "session-1", "configId": "thought_level", "value": "high"}),
    ]
}

fn fake_acp() {
    record_start();
    let mut out = std::io::stdout().lock();
    let mut send = |mut row: Value| {
        row["jsonrpc"] = json!("2.0");
        writeln!(out, "{row}").unwrap();
        out.flush().unwrap();
    };
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        record("line", json!(line));
        let row: Value = serde_json::from_str(&line).unwrap();
        if row["id"].is_null() {
            continue;
        }
        let result = match row["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": 1,
                "agentCapabilities": {"promptCapabilities": {"image": true},
                    "loadSession": true, "sessionCapabilities": {"resume": {}}},
                "authMethods": []}),
            "session/list" => json!({"sessions": []}),
            "session/new" => json!({"sessionId": "session-1", "configOptions": acp_options()}),
            "session/resume" => json!({"configOptions": acp_options()}),
            "session/prompt" => json!({"stopReason": "end_turn"}),
            _ => json!({}),
        };
        send(json!({"id": row["id"], "result": result}));
    }
}

fn acp_adapter_sends_only_user_text() {
    let scratch = scratch("acp");
    let before = parent_env();
    let cwd = scratch.root.path().to_path_buf();
    let seen = runtime().block_on(async {
        converse(&acp_agent(&scratch), &cwd).await;
        read_capture(&scratch.capture)
    });

    check_acp(
        &seen,
        &before,
        PLAIN,
        &cwd,
        false,
        &[FIRST, SECOND],
        &ACP_DIRECT,
    );
    assert_user_text_once(&seen);
}

/// How an ACP agent must be launched: the arguments after the program, and the variables added to
/// its environment (name and value).
struct AcpLaunch<'a> {
    args: &'a [&'a str],
    env: &'a [(&'a str, Option<&'a str>)],
}

/// The adapter tests pass only `--agent`, so that the stand-in knows its role.
const ACP_DIRECT: AcpLaunch = AcpLaunch {
    args: &["--agent"],
    env: &[],
};

/// Everything one ACP agent process was given. `resume` is true when Shipment resumed an existing
/// session with the protocol's own `session/resume`.
fn check_acp(
    seen: &Seen,
    before: &BTreeMap<String, String>,
    flags: Flags,
    cwd: &Path,
    resume: bool,
    texts: &[&str],
    launch: &AcpLaunch,
) {
    assert_eq!(
        seen.args, launch.args,
        "launch arguments are not on the allow-list"
    );
    let added = added_env(before, &seen.env);
    assert_added_env(&added, launch.env, flags);
    let calls = acp_picked_calls();
    let mut calls_seen = 0;

    let mut texts_left = texts.iter();
    let mut methods = Vec::new();
    for row in rows(seen) {
        let method = row["method"]
            .as_str()
            .expect("a request or notification")
            .to_owned();
        expect_keys(
            &row,
            &["jsonrpc", "id", "method", "params"],
            &format!("{method} line"),
        );
        assert_eq!(row["jsonrpc"], "2.0");
        let params = &row["params"];
        match method.as_str() {
            "initialize" => {
                expect_keys(
                    params,
                    &["protocolVersion", "clientCapabilities", "clientInfo"],
                    "initialize params",
                );
                assert_eq!(params["protocolVersion"], 1);
                assert_eq!(
                    params["clientCapabilities"],
                    json!({"fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false, "elicitation": {"form": {}}}),
                    "client capabilities widened"
                );
                assert_eq!(
                    params["clientInfo"],
                    json!({"name": "verre", "version": env!("CARGO_PKG_VERSION")}),
                    "clientInfo is not on the allow-list"
                );
            }
            "session/new" => assert_eq!(
                params,
                &json!({"cwd": cwd, "mcpServers": []}),
                "session/new is not on the allow-list (no MCP server may be offered)"
            ),
            "session/resume" => assert_eq!(
                params,
                &json!({"sessionId": "session-1", "cwd": cwd, "mcpServers": []}),
                "session/resume is not on the allow-list (no MCP server may be offered)"
            ),
            "session/prompt" => assert_eq!(
                params,
                &json!({"sessionId": "session-1",
                    "prompt": [{"type": "text", "text": texts_left.next().unwrap()}]}),
                "the user's text must arrive byte for byte as the only prompt content"
            ),
            "session/set_config_option" => {
                assert!(
                    flags.picked && calls_seen < calls.len(),
                    "unexpected session/set_config_option: {params}"
                );
                assert_eq!(
                    params, &calls[calls_seen],
                    "session/set_config_option is not on the allow-list"
                );
                calls_seen += 1;
            }
            "session/close" => assert_eq!(params, &json!({"sessionId": "session-1"})),
            other => {
                panic!("method {other} sent to the ACP agent is not on the allow-list: {params}")
            }
        }
        methods.push(method);
    }
    let mut expected = vec![
        "initialize",
        if resume {
            "session/resume"
        } else {
            "session/new"
        },
    ];
    if flags.picked {
        expected.extend(calls.iter().map(|_| "session/set_config_option"));
    }
    expected.extend(texts.iter().map(|_| "session/prompt"));
    assert_eq!(
        methods[..expected.len()],
        expected[..],
        "the conversation changed: {methods:?}"
    );
    assert!(
        methods[expected.len()..]
            .iter()
            .all(|method| method == "session/close"),
        "{methods:?}"
    );
    assert_eq!(texts_left.next(), None, "every message was sent");
    assert_no_injection_words(&seen.args, &added);
}

// ----------------------------------------------------------------------------------------------
// The agents' own folders
// ----------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    directory: bool,
    len: u64,
    modified: Option<SystemTime>,
    content: Vec<u8>,
}

/// Every path under `root`, with size, content and modified time for files. Folder times are left
/// out: Windows updates them lazily, and a file added or removed shows in the list of paths anyway.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if meta.is_dir() {
                let entry = Entry {
                    directory: true,
                    len: 0,
                    modified: None,
                    content: Vec::new(),
                };
                out.insert(relative, entry);
                walk(root, &path, out);
            } else {
                let entry = Entry {
                    directory: false,
                    len: meta.len(),
                    modified: Some(meta.modified().unwrap()),
                    content: fs::read(&path).unwrap(),
                };
                out.insert(relative, entry);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Writes the files and dates them years ago, so that any rewrite changes the time.
fn plant_files(root: &Path, files: &[(&str, &str)]) {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for (path, content) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
}

/// A few files in each agent's folder.
fn plant(home: &Path) {
    plant_files(
        home,
        &[
            (".claude/settings.json", "{\"keep\":\"claude settings\"}"),
            (
                ".claude/projects/scratch/00000000-0000-4000-8000-000000000001.jsonl",
                "{\"type\":\"summary\"}\n",
            ),
            (".codex/config.toml", "model = \"keep-this\"\n"),
            (".codex/sessions/2020/01/01/rollout.jsonl", "{\"keep\":1}\n"),
            (".gemini/settings.json", "{\"keep\":\"gemini\"}"),
            (
                ".agents/skills/example/SKILL.md",
                "# keep this skill exactly\n",
            ),
        ],
    );
}

fn vendor_only<'a>(
    map: &'a BTreeMap<PathBuf, Entry>,
    vendor: &[&str],
) -> BTreeMap<PathBuf, &'a Entry> {
    map.iter()
        .filter(|(path, _)| {
            path.components()
                .next()
                .is_some_and(|first| vendor.iter().any(|name| first.as_os_str() == *name))
        })
        .map(|(path, entry)| (path.clone(), entry))
        .collect()
}

/// Lines that say what is different between two snapshots, empty when nothing is.
fn changes(
    before: &BTreeMap<PathBuf, impl AsEntry>,
    after: &BTreeMap<PathBuf, impl AsEntry>,
) -> Vec<String> {
    let mut out = Vec::new();
    for path in before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        match (before.get(path), after.get(path)) {
            (Some(was), Some(now)) if was.entry() == now.entry() => {}
            (Some(was), Some(now)) => {
                let (was, now) = (was.entry(), now.entry());
                out.push(format!(
                    "{} changed (size {} -> {}, time {:?} -> {:?}, same content: {})",
                    path.display(),
                    was.len,
                    now.len,
                    was.modified,
                    now.modified,
                    was.content == now.content
                ));
            }
            (Some(_), None) => out.push(format!("{} was removed", path.display())),
            (None, _) => out.push(format!("{} was added", path.display())),
        }
    }
    out
}

trait AsEntry {
    fn entry(&self) -> &Entry;
}

impl AsEntry for Entry {
    fn entry(&self) -> &Entry {
        self
    }
}

impl AsEntry for &Entry {
    fn entry(&self) -> &Entry {
        self
    }
}

/// A project folder for one run, with the files an agent reads its instructions from. Nothing in it
/// may change, whatever the run does: not a byte, not a modified time, no file added or removed.
/// Each run has its own folder, and the capture file is kept outside it.
struct Project {
    path: PathBuf,
    before: BTreeMap<PathBuf, Entry>,
}

fn project(scratch: &Scratch, name: &str) -> Project {
    let raw = scratch.root.path().join(format!("project-{name}"));
    fs::create_dir_all(&raw).unwrap();
    plant_files(
        &raw,
        &[
            ("CLAUDE.md", "# project rules\nkeep this exactly\n"),
            ("AGENTS.md", "# agents file\nkeep this exactly\n"),
            ("GEMINI.md", "# gemini file\n"),
            (
                ".mcp.json",
                "{\"mcpServers\":{\"keep\":{\"command\":\"x\"}}}",
            ),
            (
                ".claude/settings.local.json",
                "{\"keep\":\"local settings\"}",
            ),
            (
                ".claude/skills/demo/SKILL.md",
                "# keep this skill exactly\n",
            ),
            (".codex/config.toml", "model = \"keep-this\"\n"),
        ],
    );
    // Spelled the way the Core spells it: the real path, without the Windows `\\?\` prefix.
    let canonical = raw.canonicalize().unwrap();
    let path = match canonical
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
    {
        Some(plain) => PathBuf::from(plain),
        None => canonical,
    };
    let before = snapshot(&path);
    assert!(
        before.len() >= 7,
        "the planted project files are in the snapshot"
    );
    Project { path, before }
}

impl Project {
    fn finish(self) {
        let after = snapshot(&self.path);
        let changed = changes(&self.before, &after);
        assert!(
            changed.is_empty(),
            "the project folder changed during the run: {changed:#?}"
        );
    }
}

fn vendor_folders_unchanged_in_scratch_home() {
    const VENDOR: [&str; 4] = [".claude", ".codex", ".gemini", ".agents"];
    let scratch = scratch("folders");
    plant(&scratch.home);
    let before = snapshot(&scratch.home);
    assert!(before.len() >= 14, "the planted files are in the snapshot");
    let direct = ["claude", "codex", "acp"].map(|name| project(&scratch, name));
    let core = ["core-claude", "core-codex", "core-acp"].map(|name| project(&scratch, name));
    runtime().block_on(async {
        let projects = scratch.home.join(".claude").join("projects");
        let claude = ClaudeAgent::from_spec(Some(spec_with_capture(&scratch)), projects);
        let (sink, mut events) = mpsc::unbounded_channel();
        let session = claude.start(request(&direct[0].path), sink).await.unwrap();
        turn_end(&mut events).await;
        // Claude also reads its own session list from the folder.
        let _ = claude.list(None).await;
        session.detach().await;
        claude.shutdown().await;

        converse(
            &CodexAgent::from_spec(Some(spec_with_capture(&scratch))),
            &direct[1].path,
        )
        .await;
        converse(&acp_agent(&scratch), &direct[2].path).await;

        // The Core as the app runs it on this home: it watches and lists the agents' history
        // folders, starts a chat for each agent, releases it and resumes it with a new message.
        drive_core(
            &scratch,
            &[
                Chat::new("claude", claude_agent(&scratch), &core[0]),
                Chat::new("codex", codex_agent(&scratch), &core[1]),
                Chat::new(
                    "inject",
                    Arc::new(acp_agent(&scratch)) as Arc<dyn Agent>,
                    &core[2],
                ),
            ],
            true,
            true,
            false,
        )
        .await;
    });
    for project in direct.into_iter().chain(core) {
        project.finish();
    }
    let after = snapshot(&scratch.home);
    let (before_vendor, after_vendor) =
        (vendor_only(&before, &VENDOR), vendor_only(&after, &VENDOR));
    let changes = changes(&before_vendor, &after_vendor);
    assert!(
        changes.is_empty(),
        "an agent's own folder changed (files, sizes, contents or modified times): {changes:#?}"
    );
    // Shipment's own state may appear under .verre and nowhere else in the home folder.
    for path in after.keys().filter(|path| !before.contains_key(*path)) {
        assert!(
            path.starts_with(".verre"),
            "Shipment wrote {} in the home folder",
            path.display()
        );
    }
}

// ----------------------------------------------------------------------------------------------
// Through the Core, the way the app does it: a WebSocket request `threads.start`, `threads.send`
// ----------------------------------------------------------------------------------------------

struct Ws {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    session: String,
    /// Events that arrived while a call waited for its reply. They are kept, in order, so that a
    /// later wait still sees an event that was already there.
    events: VecDeque<Value>,
}

impl Ws {
    async fn recv(&mut self) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(30), self.socket.next())
            .await
            .expect("the Core answered")
            .unwrap()
            .unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn call(&mut self, method: &str, mut params: Value) -> Value {
        if method == "app.hello" {
            params["session"] = json!(self.session);
        }
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"id": id, "method": method, "params": params});
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await
            .unwrap();
        loop {
            let frame = self.recv().await;
            if frame["id"] == id {
                assert!(frame["error"].is_null(), "{method}: {frame}");
                return frame["result"].clone();
            }
            if frame["event"].is_string() {
                self.events.push_back(frame);
            }
        }
    }

    async fn until_completed(&mut self, thread: &str) {
        let done = |frame: &Value| {
            frame["event"] == "thread.completed" && frame["data"]["thread"]["id"] == thread
        };
        if let Some(position) = self.events.iter().position(done) {
            self.events.remove(position);
            return;
        }
        loop {
            let frame = self.recv().await;
            if done(&frame) {
                return;
            }
            if frame["event"].is_string() {
                self.events.push_back(frame);
            }
        }
    }
}

/// A plain HTTP POST of a JSON body; the local sign-in is the only call that needs it.
async fn post_json(addr: std::net::SocketAddr, path: &str, origin: &str, body: &Value) -> Value {
    let body = body.to_string();
    let request = format!(
        "POST {path} HTTP/1.1\r\nConnection: close\r\nHost: {addr}\r\nOrigin: {origin}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut data = Vec::new();
    socket.read_to_end(&mut data).await.unwrap();
    let data = String::from_utf8(data).unwrap();
    let (head, body) = data.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "sign-in failed: {head}");
    serde_json::from_str(body).unwrap()
}

fn claude_agent(scratch: &Scratch) -> Arc<dyn Agent> {
    let projects = scratch.home.join(".claude").join("projects");
    Arc::new(ClaudeAgent::from_spec(
        Some(spec_with_capture(scratch)),
        projects,
    ))
}

fn codex_agent(scratch: &Scratch) -> Arc<dyn Agent> {
    Arc::new(CodexAgent::from_spec(Some(spec_with_capture(scratch))))
}

/// One chat of one agent in the Core test, in its own project folder.
struct Chat {
    agent_id: &'static str,
    agent: Arc<dyn Agent>,
    cwd: PathBuf,
}

impl Chat {
    fn new(agent_id: &'static str, agent: Arc<dyn Agent>, project: &Project) -> Self {
        Self {
            agent_id,
            agent,
            cwd: project.path.clone(),
        }
    }
}

/// The options a user picks for each agent: a model, a mode and a thinking level, none of them the
/// default, in the words that agent's own option list uses.
fn picked_options(agent_id: &str) -> Value {
    match agent_id {
        "claude" => json!({"model": "sonnet", "mode": "plan", "effort": "high"}),
        "codex" => json!({"model": "fixture-b", "mode": "plan", "effort": "high"}),
        _ => json!({"model": "m2", "mode": "plan", "thought_level": "high"}),
    }
}

/// Starts a real `Core` on the scratch home with the given agents and drives one chat per agent
/// through its WebSocket API: `threads.start` with the first message (and the picked options, if
/// `picked`), then (after releasing the agent process first, if `release` is set) `threads.send`
/// with the second one.
async fn drive_core(
    scratch: &Scratch,
    chats: &[Chat],
    release: bool,
    read_history: bool,
    picked: bool,
) {
    let mut registry = Registry::new(chats.iter().map(|chat| chat.agent.clone())).unwrap();
    if read_history {
        registry = registry
            .watch_history(
                "claude",
                vec![scratch.home.join(".claude").join("projects")],
            )
            .watch_history("codex", vec![scratch.home.join(".codex")]);
    }
    let home = Home::open(scratch.home.join(".verre"), scratch.home.clone()).unwrap();
    let token = home.local_token();
    let core = Core::new(home, registry);
    if read_history {
        core.refresh_history().await;
    }
    let server = Server::bind(core, Some(0)).await.unwrap();
    let addr = server.address();
    let (stop, shutdown) = oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve(async {
        let _ = shutdown.await;
    }));
    let origin = format!("http://{addr}");
    let auth = post_json(addr, "/api/auth/local", &origin, &json!({"token": token})).await;
    let mut request = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", HeaderValue::from_str(&origin).unwrap());
    let (socket, _) = connect_async(request).await.unwrap();
    let mut ws = Ws {
        socket,
        next_id: 0,
        session: auth["session"].as_str().unwrap().to_owned(),
        events: VecDeque::new(),
    };
    ws.call(
        "app.hello",
        json!({"clientName": "e2e", "protocolVersion": 1}),
    )
    .await;
    for chat in chats {
        let mut start = json!({"agentId": chat.agent_id, "cwd": chat.cwd,
            "content": [{"type": "text", "text": FIRST}]});
        if picked {
            start["options"] = picked_options(chat.agent_id);
        }
        let started = ws.call("threads.start", start).await;
        let thread = started["thread"]["id"].as_str().unwrap().to_owned();
        ws.until_completed(&thread).await;
        if release {
            ws.call("threads.detach", json!({"threadId": thread, "force": true}))
                .await;
        }
        ws.call(
            "threads.send",
            json!({"threadId": thread, "content": [{"type": "text", "text": SECOND}]}),
        )
        .await;
        ws.until_completed(&thread).await;
        ws.call("threads.detach", json!({"threadId": thread, "force": true}))
            .await;
    }
    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    for chat in chats {
        chat.agent.shutdown().await;
    }
}

/// Claude Code is also started once to ask it for its options. That process gets no message.
fn split_probes(all: Vec<Seen>) -> (Vec<Seen>, Vec<Seen>) {
    all.into_iter().partition(|seen| {
        seen.args
            .iter()
            .any(|arg| arg == "--no-session-persistence")
    })
}

/// The options probe: the usual launch plus `--no-session-persistence` (nothing is saved), and
/// only the initialize request on its input.
fn check_claude_probe(seen: &Seen, before: &BTreeMap<String, String>, flags: Flags) {
    let fixed = CLAUDE_ARGS.len() - 1;
    assert_eq!(seen.args.len(), fixed + 3, "{:?}", seen.args);
    assert_eq!(seen.args[fixed], "--session-id");
    assert_eq!(seen.args[fixed + 2], "--no-session-persistence");
    let allowed: Vec<&str> = CLAUDE_ARGS.iter().map(|(arg, _)| *arg).collect();
    assert_eq!(seen.args[..fixed], allowed[..fixed]);
    let added = added_env(before, &seen.env);
    let want: Vec<(&str, Option<&str>)> = CLAUDE_ENV
        .iter()
        .map(|(name, value, _)| (*name, *value))
        .collect();
    assert_added_env(&added, &want, flags);
    let rows = rows(seen);
    assert_eq!(rows.len(), 1, "the options probe receives no message");
    assert_eq!(rows[0]["request"], json!({"subtype": "initialize"}));
}

/// The three adapters through the Core. `picked` starts each chat with the options of
/// `picked_options()`, which must then reach the agent only through its own switches, at start and
/// again after a resume.
fn s1b_core(release: bool, picked: bool) {
    let flags = Flags {
        capture_added: true,
        picked,
    };

    // Claude
    let scratch_claude = scratch("core-claude");
    let before = parent_env();
    let work = project(&scratch_claude, "claude");
    runtime().block_on(drive_core(
        &scratch_claude,
        &[Chat::new("claude", claude_agent(&scratch_claude), &work)],
        release,
        false,
        picked,
    ));
    let (probes, processes) = split_probes(read_processes(&scratch_claude.capture));
    for probe in &probes {
        check_claude_probe(probe, &before, PLAIN);
    }
    let refs: Vec<&Seen> = processes.iter().collect();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        let id = check_claude(&processes[0], &before, flags, None, &[FIRST]);
        check_claude(&processes[1], &before, flags, Some(&id), &[SECOND]);
    } else {
        assert_eq!(processes.len(), 1);
        check_claude(&processes[0], &before, flags, None, &[FIRST, SECOND]);
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);
    let claude_resumed = processes.get(1).map(|seen| seen.lines.clone());
    work.finish();

    // Codex
    let scratch_codex = scratch("core-codex");
    let before = parent_env();
    let work = project(&scratch_codex, "codex");
    runtime().block_on(drive_core(
        &scratch_codex,
        &[Chat::new("codex", codex_agent(&scratch_codex), &work)],
        release,
        false,
        picked,
    ));
    let processes = read_processes(&scratch_codex.capture);
    let refs: Vec<&Seen> = processes.iter().collect();
    let cwd_text = work.path.to_string_lossy().into_owned();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        check_codex(&processes[0], &before, flags, &cwd_text, false, &[FIRST]);
        check_codex(&processes[1], &before, flags, &cwd_text, true, &[SECOND]);
    } else {
        assert_eq!(processes.len(), 1);
        check_codex(
            &processes[0],
            &before,
            flags,
            &cwd_text,
            false,
            &[FIRST, SECOND],
        );
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);
    work.finish();

    // ACP
    let scratch_acp = scratch("core-acp");
    let before = parent_env();
    let work = project(&scratch_acp, "acp");
    runtime().block_on(drive_core(
        &scratch_acp,
        &[Chat::new(
            "inject",
            Arc::new(acp_agent(&scratch_acp)) as Arc<dyn Agent>,
            &work,
        )],
        release,
        false,
        picked,
    ));
    let processes = read_processes(&scratch_acp.capture);
    let refs: Vec<&Seen> = processes.iter().collect();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        check_acp(
            &processes[0],
            &before,
            flags,
            &work.path,
            false,
            &[FIRST],
            &ACP_DIRECT,
        );
        check_acp(
            &processes[1],
            &before,
            flags,
            &work.path,
            true,
            &[SECOND],
            &ACP_DIRECT,
        );
    } else {
        assert_eq!(processes.len(), 1);
        check_acp(
            &processes[0],
            &before,
            flags,
            &work.path,
            false,
            &[FIRST, SECOND],
            &ACP_DIRECT,
        );
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);
    if release {
        // The resumed processes were given the new text only.
        for lines in [claude_resumed.unwrap(), processes[1].lines.clone()] {
            assert!(
                !lines.iter().any(|line| line.contains("MARKER-ONE")),
                "old text was replayed to a resumed agent"
            );
        }
    }
    work.finish();
}

fn core_passes_only_user_text() {
    s1b_core(false, false);
}

fn resumed_chat_gets_only_the_new_text() {
    s1b_core(true, false);
}

/// Model, mode and thinking level chosen by the user: at start they reach each agent only through
/// that agent's own switch (Claude: launch flags; Codex: the model on `thread/start`, the effort and
/// collaboration mode on `turn/start`; ACP: `session/set_config_option`), and after a resume only
/// through the same kind of switch, with nothing else added.
fn picked_options_reach_the_agent_only_as_its_own_switches() {
    s1b_core(false, true);
    s1b_core(true, true);
}

// ----------------------------------------------------------------------------------------------
// The launch of every built-in agent, as the app builds it
// ----------------------------------------------------------------------------------------------

/// Every built-in ACP agent: id, the program name the app looks for, the arguments it must launch
/// with, and the variables it adds to the environment. Written by hand from the agents' own
/// documented switches. A preset added or removed in `registry.rs` makes the test fail until this
/// list says so; an argument or variable changed or added does too.
#[allow(clippy::type_complexity)]
const PRESETS: &[(&str, &str, &[&str], &[(&str, &str)])] = &[
    ("antigravity", "agy", &["acp"], &[]),
    (
        "devin",
        "devin",
        &["acp", "--process-model", "in-process"],
        &[],
    ),
    ("kiro", "kiro-cli", &["acp"], &[]),
    ("gemini", "gemini", &["--acp"], &[]),
    ("opencode", "opencode", &["acp"], &[]),
    ("cursor", "cursor-agent", &["acp"], &[]),
    ("copilot", "copilot", &["--acp"], &[]),
    ("goose", "goose", &["acp"], &[]),
    ("cline", "cline", &["--acp"], &[]),
    ("kimi", "kimi-code", &["acp"], &[]),
    ("qwen-code", "qwen", &["--acp"], &[]),
    (
        "droid",
        "droid",
        &["exec", "--output-format", "acp-daemon"],
        &[
            ("DROID_DISABLE_AUTO_UPDATE", "true"),
            ("FACTORY_DROID_AUTO_UPDATE_ENABLED", "false"),
        ],
    ),
    ("amp", "amp-acp", &[], &[]),
    (
        "auggie",
        "auggie",
        &["--acp"],
        &[("AUGMENT_DISABLE_AUTO_UPDATE", "1")],
    ),
    ("vibe", "vibe-acp", &[], &[]),
    ("kilo", "kilo", &["acp"], &[]),
    ("grok", "grok", &["agent", "stdio"], &[]),
    ("deepseek", "dsh", &["--profile", "acp"], &[]),
    ("codebuddy", "codebuddy", &["--acp"], &[]),
    ("pi", "pi-acp", &[], &[]),
];

/// Puts the environment back when the test ends, also when it fails.
struct EnvGuard(Vec<(String, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn set(&mut self, name: &str, value: Option<&Path>) {
        self.0.push((name.to_owned(), env::var_os(name)));
        match value {
            Some(value) => env::set_var(name, value),
            None => env::remove_var(name),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in self.0.drain(..).rev() {
            match value {
                Some(value) => env::set_var(&name, value),
                None => env::remove_var(&name),
            }
        }
    }
}

/// Every agent in `Registry::from_settings` (the one the app uses on start-up) is started under its
/// own program name by a stand-in, and what the stand-in receives is compared with the hand-written
/// list above. No real agent can start: the search path holds only the stand-ins, and every folder
/// the search reads (home, AppData, XDG and the like) is the scratch folder.
fn every_built_in_agent_has_the_approved_launch() {
    let scratch = scratch("launch");
    let bin = scratch.root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = |name: &str| {
        if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        }
    };
    // One copy of the test program, the other names are links to it. The copy is not the running
    // file, so the folder can be removed afterwards.
    let names: Vec<&str> = ["claude", "codex"]
        .into_iter()
        .chain(PRESETS.iter().map(|preset| preset.1))
        .collect();
    let first = bin.join(exe(names[0]));
    fs::copy(env::current_exe().unwrap(), &first).unwrap();
    for name in &names[1..] {
        let path = bin.join(exe(name));
        if fs::hard_link(&first, &path).is_err() {
            fs::copy(&first, &path).unwrap();
        }
    }

    let mut guard = EnvGuard(Vec::new());
    let nowhere = scratch.root.path().join("nowhere");
    guard.set("PATH", Some(&bin));
    for name in [
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        // Windows makes ProgramFiles and ProgramW6432 agree in the environment of a new process, so
        // they get the same folder here.
        let leaf = if name == "ProgramW6432" {
            "ProgramFiles"
        } else {
            name
        };
        guard.set(name, Some(&nowhere.join(leaf)));
    }
    guard.set("DSH_HOME", Some(&scratch.home.join(".dsh")));
    for name in [
        "NVM_DIR",
        "NVM_BIN",
        "FNM_DIR",
        "FNM_MULTISHELL_PATH",
        "VOLTA_HOME",
        "BUN_INSTALL",
        "CARGO_HOME",
        "NPM_CONFIG_PREFIX",
        "PNPM_HOME",
        "ANTHROPIC_BASE_URL",
    ] {
        guard.set(name, None);
    }

    let registry = Registry::from_settings(&verre_proto::rpc::Settings::default()).unwrap();
    let mut have: Vec<String> = registry.all().map(|agent| agent.id().to_owned()).collect();
    have.sort();
    let mut want: Vec<String> = ["claude", "codex"]
        .into_iter()
        .chain(PRESETS.iter().map(|preset| preset.0))
        .map(str::to_owned)
        .collect();
    want.sort();
    assert_eq!(
        have, want,
        "the built-in agents are not the list in this test: add or remove the entry, with its launch"
    );

    for id in want {
        let capture = scratch.root.path().join(format!("capture-{id}.jsonl"));
        env::set_var(CAPTURE, &capture);
        let before = parent_env();
        let work = project(&scratch, &id);
        let agent = registry.get(&id).unwrap();
        runtime().block_on(async {
            let (sink, mut events) = mpsc::unbounded_channel();
            let session = agent
                .start(request(&work.path), sink)
                .await
                .unwrap_or_else(|error| panic!("{id} did not start: {error:?}"));
            turn_end(&mut events).await;
            session.detach().await;
            agent.shutdown().await;
        });
        assert!(
            capture.is_file(),
            "{id}: the stand-in was not started, so something else was"
        );
        let processes = read_processes(&capture);
        assert_eq!(
            processes.len(),
            1,
            "{id}: one process, got {}",
            processes.len()
        );
        let seen = &processes[0];
        let flags = Flags {
            capture_added: false,
            picked: false,
        };
        match id.as_str() {
            "claude" => {
                check_claude(seen, &before, flags, None, &[FIRST]);
            }
            "codex" => check_codex(
                seen,
                &before,
                flags,
                &work.path.to_string_lossy(),
                false,
                &[FIRST],
            ),
            _ => {
                let preset = PRESETS.iter().find(|preset| preset.0 == id).unwrap();
                let env: Vec<(&str, Option<&str>)> = preset
                    .3
                    .iter()
                    .map(|(name, value)| (*name, Some(*value)))
                    .collect();
                check_acp(
                    seen,
                    &before,
                    flags,
                    &work.path,
                    false,
                    &[FIRST],
                    &AcpLaunch {
                        args: preset.2,
                        env: &env,
                    },
                );
            }
        }
        assert_markers_once(&[seen], &["MARKER-ONE-5b1f"]);
        work.finish();
    }
    env::remove_var(CAPTURE);
    drop(guard);
}
