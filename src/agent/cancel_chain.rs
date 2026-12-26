//! Lightweight cancellation propagation across `lifecycle=linked` background jobs.
//!
//! No session lock graph or rollback registry — only a list of cancel marker
//! file paths passed via `GAP_LINKED_CANCEL`.

use super::session::SessionStore;
use anyhow::{Context, Result};
use std::path::PathBuf;

pub(super) const CANCEL: &str = "GAP_LINKED_CANCEL";
/// Lightweight marker indicating a child harness was launched inside a parent
/// tool call so its `--session` lookup stays workspace-local.
pub(super) const SUBAGENT: &str = "GAP_SUBAGENT";

pub(super) fn inherited() -> Result<Vec<PathBuf>> {
    match std::env::var_os(CANCEL) {
        Some(raw) => Ok(serde_json::from_str(
            raw.to_str().context("Invalid linked cancellation scope")?,
        )?),
        None => Ok(Vec::new()),
    }
}

pub(super) fn scope(session: &SessionStore) -> PathBuf {
    scope_for(&session.path, session.turn_id)
}

pub(super) fn scope_for(session_path: &std::path::Path, turn_id: uuid::Uuid) -> PathBuf {
    session_path.with_extension(format!("cancel-{turn_id}"))
}

pub(super) fn chain(session: &SessionStore) -> Result<Vec<PathBuf>> {
    chain_for(&session.path, session.turn_id)
}

pub(super) fn chain_for(
    session_path: &std::path::Path,
    turn_id: uuid::Uuid,
) -> Result<Vec<PathBuf>> {
    let mut paths = inherited()?;
    paths.push(std::path::absolute(scope_for(session_path, turn_id))?);
    Ok(paths)
}
