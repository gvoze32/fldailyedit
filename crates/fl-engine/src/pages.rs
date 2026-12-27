//! Where a run keeps the pages it reads.
//!
//! An update keeps them in the state directory. A preview saves nothing, so it
//! works on a copy in a temporary folder, which lasts as long as the app: the
//! update after it takes over what the preview has downloaded.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use tempfile::TempDir;

use crate::paths::StatePaths;

/// The page caches of one run.
#[derive(Debug, Clone)]
pub(crate) struct PageCaches {
    /// Folder of the FotMob club pages.
    pub(crate) teams: PathBuf,
    /// File of the league statistics.
    pub(crate) tactics: PathBuf,
}

impl PageCaches {
    fn saved(paths: &StatePaths) -> Self {
        Self {
            teams: paths.team_cache_dir(),
            tactics: paths.tactics_cache(),
        }
    }

    /// Take over every page `other` has and this one lacks or has older.
    fn take_newer(&self, other: &Self) {
        copy_if_newer(&other.tactics, &self.tactics);
        let Ok(pages) = fs::read_dir(&other.teams) else {
            return;
        };
        for page in pages.flatten() {
            copy_if_newer(&page.path(), &self.teams.join(page.file_name()));
        }
    }
}

/// A page that cannot be copied is only downloaded again.
fn copy_if_newer(from: &Path, to: &Path) {
    let changed = |path| fs::metadata(path).and_then(|file| file.modified()).ok();
    let Some(new) = changed(from) else {
        return;
    };
    if changed(to).is_some_and(|old| old >= new) {
        return;
    }
    let copied = to
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::copy(from, to));
    if let Err(error) = copied {
        tracing::warn!("Could not reuse {}: {error}", from.display());
    }
}

/// The pages of this session's previews, deleted with the last clone.
#[derive(Debug, Clone, Default)]
pub struct PreviewPages(Arc<OnceLock<TempDir>>);

impl PreviewPages {
    /// The caches a run works with.
    pub(crate) fn caches(&self, paths: &StatePaths, preview: bool) -> io::Result<PageCaches> {
        let saved = PageCaches::saved(paths);
        let previewed = |dir: &TempDir| PageCaches::saved(&StatePaths::new(dir.path()));
        if !preview {
            if let Some(dir) = self.0.get() {
                saved.take_newer(&previewed(dir));
            }
            return Ok(saved);
        }
        let dir = match self.0.get() {
            Some(dir) => dir,
            None => {
                let new = tempfile::tempdir()?;
                self.0.get_or_init(|| new)
            }
        };
        let pages = previewed(dir);
        pages.take_newer(&saved);
        Ok(pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    /// Write a page as it was `minutes` ago.
    fn write(pages: &PageCaches, team: &str, text: &str, minutes: u64) {
        fs::create_dir_all(&pages.teams).unwrap();
        let path = pages.teams.join(team);
        fs::write(&path, text).unwrap();
        let then = SystemTime::now() - Duration::from_secs(minutes * 60);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(then).unwrap();
    }

    fn read(pages: &PageCaches, team: &str) -> String {
        fs::read_to_string(pages.teams.join(team)).unwrap()
    }

    #[test]
    fn an_update_takes_over_what_the_preview_before_it_has_read() {
        let state = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(state.path());
        let session = PreviewPages::default();
        let saved = session.caches(&paths, false).unwrap();
        write(&saved, "1.json", "saved", 60);
        write(&saved, "2.json", "saved", 60);

        // The preview starts from the saved pages and leaves them alone.
        let preview = session.caches(&paths, true).unwrap();
        assert_eq!(read(&preview, "1.json"), "saved");
        write(&preview, "1.json", "previewed", 30);
        write(&preview, "3.json", "previewed", 30);
        fs::write(&preview.tactics, "previewed").unwrap();
        assert_eq!(read(&saved, "1.json"), "saved");
        assert!(!saved.teams.join("3.json").exists());
        assert!(!saved.tactics.exists());

        let update = session.caches(&paths, false).unwrap();
        assert_eq!(update.teams, saved.teams);
        assert_eq!(read(&update, "1.json"), "previewed");
        assert_eq!(read(&update, "2.json"), "saved");
        assert_eq!(read(&update, "3.json"), "previewed");
        assert_eq!(fs::read_to_string(&update.tactics).unwrap(), "previewed");

        // Whichever is newer counts, in both directions.
        write(&saved, "1.json", "updated", 10);
        let _ = session.caches(&paths, false).unwrap();
        assert_eq!(read(&saved, "1.json"), "updated");
        let preview = session.caches(&paths, true).unwrap();
        assert_eq!(read(&preview, "1.json"), "updated");
    }

    #[test]
    fn a_preview_leaves_nothing_behind() {
        let state = tempfile::tempdir().unwrap();
        let session = PreviewPages::default();
        let pages = session
            .caches(&StatePaths::new(state.path()), true)
            .unwrap();
        write(&pages, "1.json", "previewed", 0);
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
        drop(session);
        assert!(!pages.teams.exists());
    }
}
