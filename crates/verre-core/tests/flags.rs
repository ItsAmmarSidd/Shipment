//! M0-P2: feature flags exist only in one central list, are off in a normal build, and never
//! reach the settings types, the settings file or any Settings screen.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use verre_core::flags::{self, Flag};

// Tests in this file share one process, so the ones that change the environment take turns.
static ENV: Mutex<()> = Mutex::new(());

const ENV_NAME: &str = "VERRE_DEV_FLAGS";
const WORKTREE_ID: &str = "m0-worktree";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/verre-core sits two levels below the repository root")
        .to_path_buf()
}

fn source_files(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if matches!(
                name.as_str(),
                "target" | "node_modules" | "dist" | "bindings" | ".git"
            ) {
                continue;
            }
            source_files(&path, extensions, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| extensions.contains(&ext))
        {
            out.push(path);
        }
    }
}

fn repo_sources() -> Vec<PathBuf> {
    let root = repo_root();
    let mut files = Vec::new();
    source_files(&root.join("crates"), &["rs"], &mut files);
    source_files(&root.join("apps/web/src"), &["ts", "tsx"], &mut files);
    files
}

fn relative(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

fn files_containing(needle: &str) -> Vec<String> {
    let mut found: Vec<String> = repo_sources()
        .iter()
        .filter(|path| fs::read_to_string(path).is_ok_and(|text| text.contains(needle)))
        .map(|path| relative(path))
        .collect();
    found.sort();
    found
}

#[cfg(not(feature = "dev-flags"))]
#[test]
fn flags_all_off_in_release_build() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    for value in [WORKTREE_ID, " m0-worktree , other", "other,m0-worktree"] {
        std::env::set_var(ENV_NAME, value);
        assert!(
            !flags::enabled(Flag::M0Worktree),
            "flag on without the dev-flags feature for {value:?}"
        );
        assert!(
            flags::enabled_ids().is_empty(),
            "ids reported without the dev-flags feature for {value:?}"
        );
    }
    std::env::remove_var(ENV_NAME);
    assert!(!flags::enabled(Flag::M0Worktree));
    assert!(flags::enabled_ids().is_empty());
}

#[cfg(feature = "dev-flags")]
#[test]
fn flags_on_only_in_dev_build_when_named() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(Flag::M0Worktree.id(), WORKTREE_ID);
    assert!(flags::ALL.contains(&Flag::M0Worktree));

    std::env::remove_var(ENV_NAME);
    assert!(
        !flags::enabled(Flag::M0Worktree),
        "on with the variable unset"
    );
    assert!(flags::enabled_ids().is_empty());

    std::env::set_var(ENV_NAME, WORKTREE_ID);
    assert!(flags::enabled(Flag::M0Worktree), "off although named");
    assert_eq!(flags::enabled_ids(), vec![WORKTREE_ID.to_string()]);

    std::env::set_var(ENV_NAME, " other , m0-worktree ");
    assert!(
        flags::enabled(Flag::M0Worktree),
        "off although named among others"
    );

    std::env::set_var(ENV_NAME, "some-other-flag");
    assert!(
        !flags::enabled(Flag::M0Worktree),
        "on when only another id is named"
    );
    assert!(flags::enabled_ids().is_empty());

    std::env::set_var(ENV_NAME, "m0-worktree-extra");
    assert!(
        !flags::enabled(Flag::M0Worktree),
        "matched by prefix instead of whole id"
    );

    std::env::remove_var(ENV_NAME);
}

#[test]
fn flags_declared_only_in_central_list() {
    let this_test = "crates/verre-core/tests/flags.rs";

    let env_readers = files_containing(ENV_NAME);
    assert_eq!(
        env_readers,
        vec![
            "crates/verre-core/src/flags.rs".to_string(),
            this_test.to_string()
        ],
        "{ENV_NAME} must be read only in flags.rs"
    );

    let id_users = files_containing(WORKTREE_ID);
    assert_eq!(
        id_users,
        vec![
            "apps/web/src/lib/flags.ts".to_string(),
            "crates/verre-core/src/flags.rs".to_string(),
            this_test.to_string(),
        ],
        "the id {WORKTREE_ID} must be declared only in the two central lists"
    );
}

#[test]
fn flags_absent_from_settings() {
    let defaults = serde_json::to_string(&verre_proto::rpc::Settings::default()).unwrap();
    let mut words: Vec<String> = vec!["devflag".into(), "dev_flags".into(), "flags".into()];
    words.push(WORKTREE_ID.into());
    let lowered = defaults.to_lowercase();
    for word in &words {
        assert!(
            !lowered.contains(word.as_str()),
            "default settings mention {word:?}: {defaults}"
        );
    }

    let mut screens = Vec::new();
    source_files(
        &repo_root().join("apps/web/src/components/settings"),
        &["ts", "tsx"],
        &mut screens,
    );
    assert!(!screens.is_empty(), "settings screens not found");
    for path in screens {
        let text = fs::read_to_string(&path).unwrap();
        for word in [
            WORKTREE_ID,
            "lib/flags",
            "isFlagEnabled",
            "devFlags",
            "dev_flags",
        ] {
            assert!(
                !text.contains(word),
                "{} mentions {word:?}",
                relative(&path)
            );
        }
    }
}

#[test]
fn flags_reported_to_screen() {
    // The wire type carries the field, a normal build reports none, and the core fills it
    // from the central list.
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let info = verre_proto::rpc::AppInfo {
        version: String::new(),
        protocol_version: 0,
        platform: String::new(),
        hostname: String::new(),
        home_dir: String::new(),
        data_dir: String::new(),
        quick_chat_dirs: Vec::new(),
        remote_client: false,
        dev_flags: flags::enabled_ids(),
    };
    let wire = serde_json::to_value(&info).unwrap();
    assert!(
        wire["devFlags"].is_array(),
        "hello reply lacks devFlags: {wire}"
    );
    #[cfg(not(feature = "dev-flags"))]
    {
        std::env::set_var(ENV_NAME, WORKTREE_ID);
        assert_eq!(wire["devFlags"], serde_json::json!([]));
        assert!(flags::enabled_ids().is_empty());
        std::env::remove_var(ENV_NAME);
    }

    // The hello handler returns `Core::app_info`, so ask a real core with an empty registry.
    let root = std::env::temp_dir().join(format!("shipment-flags-test-{}", std::process::id()));
    let reported = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let home = verre_core::home::Home::open(root.join(".verre"), root.clone()).unwrap();
        let registry = verre_core::registry::Registry::new(Vec::<
            std::sync::Arc<dyn verre_agent_api::Agent>,
        >::new())
        .unwrap();
        verre_core::Core::new(home, registry)
            .app_info(false)
            .dev_flags
    });
    let _ = fs::remove_dir_all(&root);
    assert_eq!(
        reported,
        flags::enabled_ids(),
        "hello must report exactly the flags that are on"
    );
    #[cfg(not(feature = "dev-flags"))]
    assert!(reported.is_empty(), "a normal build reports no flags");
}
