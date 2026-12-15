//! Standing "inject nothing" test (S1b-AC5, product rule 1 and rule 2).
//!
//! A fake agent for each adapter records everything Shipment gives it: the launch arguments, the
//! environment it receives and every line on its input. The tests compare that record with an explicit
//! allow-list. A new argument, variable, field or message makes a test fail until a person has looked
//! at it and written it into the list with a reason.
//!
//! The test binary is its own fake agent, as in the adapter crates. It has no libtest harness, so it
//! does its own name filter: `cargo test -p verre-core --all-features --test inject_nothing -- <name>`.
//! It needs the `claude`, `codex` and `acp` features; CI builds with `--all-features`.

use std::{
    collections::BTreeMap,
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

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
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
    let tests: [Test; 6] = [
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
    writeln!(
        file,
        "{}",
        json!({"kind": kind, "pid": std::process::id(), "value": value})
    )
    .unwrap();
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

/// Variables Shipment adds for Claude Code, with the reason.
const CLAUDE_ENV: &[(&str, &str)] = &[
    (
        "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
        "FILE-CHECKPOINTING switch so that rewinding files works; not content",
    ),
    (CAPTURE, "set by this test to name the capture file"),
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

    check_claude(&seen, &before, None, &[FIRST, SECOND]);
    assert_user_text_once(&seen);
}

/// Everything one Claude process was given. `resume` is the native id when Shipment resumed an
/// existing chat instead of starting a new one. Returns the session id.
fn check_claude(
    seen: &Seen,
    before: &BTreeMap<String, String>,
    resume: Option<&str>,
    texts: &[&str],
) -> String {
    // The last allow-list entry is `--session-id`; a resumed chat has `--resume <id>` there.
    let allowed: Vec<&str> = CLAUDE_ARGS.iter().map(|(arg, _)| *arg).collect();
    let fixed = allowed.len() - 1;
    assert_eq!(
        seen.args.len(),
        fixed + 2,
        "an extra or missing launch argument: {:?}",
        seen.args
    );
    assert_eq!(
        seen.args[..fixed],
        allowed[..fixed],
        "the launch arguments are not the allow-list"
    );
    let session_id = seen.args.last().unwrap().clone();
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
    let mut want: Vec<String> = CLAUDE_ENV
        .iter()
        .map(|(name, _)| name.to_uppercase())
        .collect();
    want.sort();
    let mut have: Vec<String> = added.keys().map(|name| name.to_uppercase()).collect();
    have.sort();
    assert_eq!(
        have, want,
        "variables added to the agent are not the allow-list: {added:?}"
    );
    assert_eq!(added["CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"], "true");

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
            "model/list" => json!({"data": [{"id": "fixture", "model": "fixture",
                "displayName": "Fixture", "isDefault": true}]}),
            "collaborationMode/list" | "permissionProfile/list" => json!({"data": []}),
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
fn codex_allowed(method: &str, params: &Value, cwd: &str, sent: Option<&str>) {
    let exactly = |expected: Value| {
        assert_eq!(
            params, &expected,
            "{method} params are not on the allow-list"
        );
    };
    match method {
        "initialize" => {
            expect_keys(params, &["clientInfo", "capabilities"], "initialize params");
            expect_keys(
                &params["clientInfo"],
                &["name", "title", "version"],
                "clientInfo",
            );
            assert_eq!(params["clientInfo"]["name"], "verre");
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
        "permissionProfile/list" | "config/read" | "thread/start" => exactly(json!({"cwd": cwd})),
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
    assert_eq!(
        added
            .keys()
            .map(|name| name.to_uppercase())
            .collect::<Vec<_>>(),
        [CAPTURE],
        "variables added to the agent are not on the allow-list: {added:?}"
    );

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
        codex_allowed(&method, &row["params"], cwd, sent);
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
            "session/new" => json!({"sessionId": "session-1", "configOptions": []}),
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

    check_acp(&seen, &before, &cwd, false, &[FIRST, SECOND]);
    assert_user_text_once(&seen);
}

/// Everything one ACP agent process was given. `resume` is true when Shipment resumed an existing
/// session with the protocol's own `session/resume`.
fn check_acp(
    seen: &Seen,
    before: &BTreeMap<String, String>,
    cwd: &Path,
    resume: bool,
    texts: &[&str],
) {
    // This test passes only `--agent`, so that the fake knows its role. The adapter adds nothing.
    assert_eq!(
        seen.args,
        ["--agent"],
        "launch arguments are not on the allow-list"
    );
    let added = added_env(before, &seen.env);
    assert_eq!(
        added
            .keys()
            .map(|name| name.to_uppercase())
            .collect::<Vec<_>>(),
        [CAPTURE],
        "variables added to the agent are not on the allow-list: {added:?}"
    );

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
                expect_keys(&params["clientInfo"], &["name", "version"], "clientInfo");
                assert_eq!(params["clientInfo"]["name"], "verre");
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

/// A few files in each agent's folder, dated years ago so that any rewrite changes the time.
fn plant(home: &Path) {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for (path, content) in [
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
    ] {
        let path = home.join(path);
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

fn vendor_folders_unchanged_in_scratch_home() {
    const VENDOR: [&str; 4] = [".claude", ".codex", ".gemini", ".agents"];
    let scratch = scratch("folders");
    plant(&scratch.home);
    let before = snapshot(&scratch.home);
    assert!(before.len() >= 14, "the planted files are in the snapshot");
    let cwd = scratch.root.path().to_path_buf();
    runtime().block_on(async {
        let projects = scratch.home.join(".claude").join("projects");
        let claude = ClaudeAgent::from_spec(Some(spec_with_capture(&scratch)), projects);
        let (sink, mut events) = mpsc::unbounded_channel();
        let session = claude.start(request(&cwd), sink).await.unwrap();
        turn_end(&mut events).await;
        // Claude also reads its own session list from the folder.
        let _ = claude.list(None).await;
        session.detach().await;
        claude.shutdown().await;

        converse(
            &CodexAgent::from_spec(Some(spec_with_capture(&scratch))),
            &cwd,
        )
        .await;
        converse(&acp_agent(&scratch), &cwd).await;

        // The Core as the app runs it on this home: it watches and lists the agents' history
        // folders, starts a chat for each agent, releases it and resumes it with a new message.
        let project = project(&scratch);
        drive_core(
            &scratch,
            vec![
                ("claude", claude_agent(&scratch)),
                ("codex", codex_agent(&scratch)),
                ("inject", Arc::new(acp_agent(&scratch)) as Arc<dyn Agent>),
            ],
            &project,
            true,
            true,
        )
        .await;
    });
    let after = snapshot(&scratch.home);
    let (before_vendor, after_vendor) =
        (vendor_only(&before, &VENDOR), vendor_only(&after, &VENDOR));
    let mut changes = Vec::new();
    for path in before_vendor
        .keys()
        .chain(after_vendor.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        match (before_vendor.get(path), after_vendor.get(path)) {
            (Some(was), Some(now)) if was == now => {}
            (Some(was), Some(now)) => changes.push(format!(
                "{} changed (size {} -> {}, time {:?} -> {:?}, same content: {})",
                path.display(),
                was.len,
                now.len,
                was.modified,
                now.modified,
                was.content == now.content
            )),
            (Some(_), None) => changes.push(format!("{} was removed", path.display())),
            (None, _) => changes.push(format!("{} was added", path.display())),
        }
    }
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
        }
    }

    async fn until_completed(&mut self, thread: &str) {
        loop {
            let frame = self.recv().await;
            if frame["event"] == "thread.completed" && frame["data"]["thread"]["id"] == thread {
                return;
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

/// A project folder for the chats, spelled the way the Core spells it.
fn project(scratch: &Scratch) -> PathBuf {
    let path = scratch.root.path().join("project");
    fs::create_dir_all(&path).unwrap();
    let canonical = path.canonicalize().unwrap();
    match canonical
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
    {
        Some(plain) => PathBuf::from(plain),
        None => canonical,
    }
}

/// Starts a real `Core` on the scratch home with the given agents and drives one chat per agent
/// through its WebSocket API: `threads.start` with the first message, then (after releasing the
/// agent process first, if `release` is set) `threads.send` with the second one.
async fn drive_core(
    scratch: &Scratch,
    agents: Vec<(&str, Arc<dyn Agent>)>,
    cwd: &Path,
    release: bool,
    read_history: bool,
) {
    let mut registry = Registry::new(agents.iter().map(|(_, agent)| agent.clone())).unwrap();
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
    };
    ws.call(
        "app.hello",
        json!({"clientName": "e2e", "protocolVersion": 1}),
    )
    .await;
    for (agent_id, _) in &agents {
        let started = ws
            .call(
                "threads.start",
                json!({"agentId": agent_id, "cwd": cwd,
                    "content": [{"type": "text", "text": FIRST}]}),
            )
            .await;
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
    for (_, agent) in &agents {
        agent.shutdown().await;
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
fn check_claude_probe(seen: &Seen, before: &BTreeMap<String, String>) {
    let fixed = CLAUDE_ARGS.len() - 1;
    assert_eq!(seen.args.len(), fixed + 3, "{:?}", seen.args);
    assert_eq!(seen.args[fixed], "--session-id");
    assert_eq!(seen.args[fixed + 2], "--no-session-persistence");
    let allowed: Vec<&str> = CLAUDE_ARGS.iter().map(|(arg, _)| *arg).collect();
    assert_eq!(seen.args[..fixed], allowed[..fixed]);
    let added = added_env(before, &seen.env);
    assert_eq!(added.len(), CLAUDE_ENV.len(), "{added:?}");
    let rows = rows(seen);
    assert_eq!(rows.len(), 1, "the options probe receives no message");
    assert_eq!(rows[0]["request"], json!({"subtype": "initialize"}));
}

fn s1b_core(release: bool) {
    // Claude
    let scratch_claude = scratch("core-claude");
    let before = parent_env();
    let cwd = project(&scratch_claude);
    runtime().block_on(drive_core(
        &scratch_claude,
        vec![("claude", claude_agent(&scratch_claude))],
        &cwd,
        release,
        false,
    ));
    let (probes, processes) = split_probes(read_processes(&scratch_claude.capture));
    for probe in &probes {
        check_claude_probe(probe, &before);
    }
    let refs: Vec<&Seen> = processes.iter().collect();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        let id = check_claude(&processes[0], &before, None, &[FIRST]);
        check_claude(&processes[1], &before, Some(&id), &[SECOND]);
    } else {
        assert_eq!(processes.len(), 1);
        check_claude(&processes[0], &before, None, &[FIRST, SECOND]);
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);

    // Codex
    let scratch_codex = scratch("core-codex");
    let before = parent_env();
    let cwd = project(&scratch_codex);
    runtime().block_on(drive_core(
        &scratch_codex,
        vec![("codex", codex_agent(&scratch_codex))],
        &cwd,
        release,
        false,
    ));
    let processes = read_processes(&scratch_codex.capture);
    let refs: Vec<&Seen> = processes.iter().collect();
    let cwd_text = cwd.to_string_lossy();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        check_codex(&processes[0], &before, &cwd_text, false, &[FIRST]);
        check_codex(&processes[1], &before, &cwd_text, true, &[SECOND]);
    } else {
        assert_eq!(processes.len(), 1);
        check_codex(&processes[0], &before, &cwd_text, false, &[FIRST, SECOND]);
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);

    // ACP
    let scratch_acp = scratch("core-acp");
    let before = parent_env();
    let cwd = project(&scratch_acp);
    runtime().block_on(drive_core(
        &scratch_acp,
        vec![(
            "inject",
            Arc::new(acp_agent(&scratch_acp)) as Arc<dyn Agent>,
        )],
        &cwd,
        release,
        false,
    ));
    let processes = read_processes(&scratch_acp.capture);
    let refs: Vec<&Seen> = processes.iter().collect();
    if release {
        assert_eq!(processes.len(), 2, "one process to start, one to resume");
        check_acp(&processes[0], &before, &cwd, false, &[FIRST]);
        check_acp(&processes[1], &before, &cwd, true, &[SECOND]);
    } else {
        assert_eq!(processes.len(), 1);
        check_acp(&processes[0], &before, &cwd, false, &[FIRST, SECOND]);
    }
    assert_markers_once(&refs, &["MARKER-ONE-5b1f", "MARKER-TWO-9c3d"]);
    if release {
        // The resumed process was given the new text only.
        for seen in [&read_processes(&scratch_claude.capture)[1], &processes[1]] {
            assert!(
                !seen.lines.iter().any(|line| line.contains("MARKER-ONE")),
                "old text was replayed to a resumed agent"
            );
        }
    }
}

fn core_passes_only_user_text() {
    s1b_core(false);
}

fn resumed_chat_gets_only_the_new_text() {
    s1b_core(true);
}
