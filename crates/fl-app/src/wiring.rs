//! The one place that decides which [`Engine`] the shipped binary uses.

use std::path::Path;
use std::sync::Arc;

use fl_engine::api::{
    CancelToken, Championship, Environment, Progress, UpdateError, UpdateRequest, UpdateResult,
};

use crate::engine::Engine;

/// The engine the app ships with.
pub fn engine() -> Arc<dyn Engine> {
    Arc::new(LinkedEngine {
        preview: fl_engine::PreviewCache::new(),
    })
}

struct LinkedEngine {
    preview: fl_engine::PreviewCache,
}

impl Engine for LinkedEngine {
    fn run(
        &self,
        request: &UpdateRequest,
        env: &Environment,
        progress: &mut dyn FnMut(Progress),
        cancel: &CancelToken,
    ) -> Result<UpdateResult, UpdateError> {
        fl_engine::run_update_with_cache(
            request,
            env,
            &fl_engine::Services::live(),
            progress,
            cancel,
            &self.preview,
        )
    }

    fn recent_log(&self, env: &Environment, count: usize) -> anyhow::Result<String> {
        let path = fl_engine::paths::StatePaths::new(&env.state_dir).transfer_log();
        Ok(fl_engine::log::TransferLog::new(path)
            .summary_lines(count)
            .join("\n"))
    }

    fn championships(
        &self,
        save_path: &Path,
        game_root: Option<&Path>,
        env: &Environment,
    ) -> anyhow::Result<Vec<Championship>> {
        fl_engine::championships::list(save_path, game_root, env)
            .map_err(|error| anyhow::anyhow!(error.message))
    }
}
