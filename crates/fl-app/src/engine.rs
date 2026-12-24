//! The seam between the front ends and the update engine.
//!
//! The GUI and the CLI only know [`Engine`]; [`crate::wiring`] decides which
//! implementation the shipped binary uses. Tests and demos drive the same
//! screens with [`crate::scripted::ScriptedEngine`].

use std::path::Path;

use fl_engine::api::{
    CancelToken, Championship, Environment, Progress, UpdateError, UpdateRequest, UpdateResult,
};

pub trait Engine: Send + Sync {
    /// Run one update. Must report progress through `progress`, honor
    /// `cancel` until it begins the commit (see [`CancelToken::begin_commit`])
    /// and return `ErrorCode::Cancelled` when it stops because of it.
    fn run(
        &self,
        request: &UpdateRequest,
        env: &Environment,
        progress: &mut dyn FnMut(Progress),
        cancel: &CancelToken,
    ) -> Result<UpdateResult, UpdateError>;

    /// The last `count` entries of the transfer log, formatted for a terminal.
    fn recent_log(&self, env: &Environment, count: usize) -> anyhow::Result<String>;

    /// The championships (league divisions) of a save, for the setup screen.
    fn championships(
        &self,
        _save_path: &Path,
        _game_root: Option<&Path>,
        _env: &Environment,
    ) -> anyhow::Result<Vec<Championship>> {
        Ok(Vec::new())
    }
}
