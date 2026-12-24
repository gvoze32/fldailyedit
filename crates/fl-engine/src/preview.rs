//! In-memory fetch cache reused when an update immediately follows its preview.

use std::sync::Mutex;

use crate::api::{Environment, UpdateRequest};
use crate::scrape::Scraped;

#[derive(Default)]
pub struct PreviewCache {
    inner: Mutex<Option<CachedScrape>>,
}

struct CachedScrape {
    key: String,
    scraped: Scraped,
}

pub(crate) fn key(request: &UpdateRequest, env: &Environment) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        env.state_dir,
        request.edit_path,
        request.output_path,
        request.game_root,
        request.window,
        request.club,
        request.threshold,
        request.allow_overflow_release,
        request.release_policy,
        request.parts,
        request.championships,
    )
}

impl PreviewCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn store(&self, key: String, scraped: Scraped) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *inner = Some(CachedScrape { key, scraped });
    }

    pub(crate) fn take(&self, key: &str) -> Option<Scraped> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match inner.take() {
            Some(cached) if cached.key == key => Some(cached.scraped),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_matching_key_is_taken_once_and_a_mismatch_is_dropped() {
        let cache = PreviewCache::new();
        cache.store("same".into(), Scraped::default());
        assert!(cache.take("same").is_some());
        assert!(cache.take("same").is_none());

        cache.store("preview".into(), Scraped::default());
        assert!(cache.take("other").is_none());
        assert!(cache.take("preview").is_none());
    }
}
