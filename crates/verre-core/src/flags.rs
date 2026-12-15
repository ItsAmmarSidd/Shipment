//! Development-only feature flags: never a user setting, off in release builds, and each flag is deleted when its milestone ships.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    M0Worktree,
}

impl Flag {
    pub fn id(self) -> &'static str {
        match self {
            Flag::M0Worktree => "m0-worktree",
        }
    }
}

pub const ALL: &[Flag] = &[Flag::M0Worktree];

#[cfg(feature = "dev-flags")]
fn named() -> Vec<String> {
    std::env::var("VERRE_DEV_FLAGS")
        .map(|value| value.split(',').map(|id| id.trim().to_string()).collect())
        .unwrap_or_default()
}

#[cfg(not(feature = "dev-flags"))]
fn named() -> Vec<String> {
    Vec::new()
}

pub fn enabled(flag: Flag) -> bool {
    named().iter().any(|id| id == flag.id())
}

pub fn enabled_ids() -> Vec<String> {
    let named = named();
    ALL.iter()
        .filter(|flag| named.iter().any(|id| id == flag.id()))
        .map(|flag| flag.id().to_string())
        .collect()
}
