use std::time::{SystemTime, UNIX_EPOCH};

use verre_agent_api::AgentError;
use verre_proto::rpc::ErrorCode;

pub mod files;
pub mod flags;
mod history;
pub mod home;
mod links;
mod locations;
mod presence;
mod push;
mod rate_limits;
pub mod registry;
pub mod server;
pub mod service;
mod sessions;
pub mod storage;
mod voice;
pub mod workspace;
mod worktree;

pub use service::{Core, WindowTheme};

fn internal(error: impl std::fmt::Display) -> AgentError {
    AgentError::new(ErrorCode::Internal, error.to_string())
}

fn bad_request(message: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::BadRequest, message)
}

fn not_found(message: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::NotFound, message)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn page_limit(limit: Option<u32>, default: u32, max: u32) -> usize {
    limit.unwrap_or(default).clamp(1, max) as usize
}
