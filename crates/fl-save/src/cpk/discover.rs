//! Locating the game's database archives below an installation folder.
//!
//! Football Life keeps its databases in the `download` folder. PES 2021 has
//! them in `Data`, and each of its data packs brings newer ones to `download`.

use std::cmp::Reverse;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Football Life's archives that carry the databases, in overlay precedence
/// order. `data_extra.cpk` overrides `data_s2526.cpk` in-game: its Player.bin
/// is a superset (players referenced by FL26 national-squad saves exist only
/// there) and carries the in-game abilities.
const FOOTBALL_LIFE_ARCHIVES: [&str; 2] = ["data_extra.cpk", "data_s2526.cpk"];
/// How the archives of PES 2021's `Data` folder that may hold the databases
/// begin, the one that overrides the others first.
const PES_2021_ARCHIVES: [&str; 3] = ["dt36", "dt10", "dt00"];

const DOWNLOAD: &str = "download";
const DATA: &str = "Data";

const GAME_ROOT_VARIABLES: [&str; 3] = ["FL_GAME_ROOT", "FOOTBALL_LIFE_ROOT", "PES_GAME_ROOT"];
const GAME_ROOT_PARENT_VARIABLES: [&str; 3] = ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"];
const GAME_ROOT_NAMES: [&[&str]; 6] = [
    &["SP Football Life 2027"],
    &["Football Life 2027"],
    &["SP Football Life 2026"],
    &["Football Life 2026"],
    &["PES 2021"],
    &["Steam", "steamapps", "common", "eFootball PES 2021"],
];

fn dedup_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn expand_user(path: &Path) -> PathBuf {
    let mut components = path.components();
    if components
        .next()
        .is_some_and(|first| first.as_os_str() == "~")
    {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(home) = home {
            return PathBuf::from(home).join(components.as_path());
        }
    }
    path.to_path_buf()
}

fn is_file(path: &Path) -> bool {
    path.is_file()
}

fn has_name(folder: &Path, name: &str) -> bool {
    folder
        .file_name()
        .is_some_and(|own| own.eq_ignore_ascii_case(name))
}

/// Whether the file name is that of an archive the game itself numbers:
/// `dt80_700E_x64.cpk`.
fn is_numbered(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.strip_prefix("dt")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// The archives of `folder`, by their case-folded names.
fn archives_in(folder: &Path) -> Vec<PathBuf> {
    let is_archive = |path: &PathBuf| {
        let extension = path.extension();
        extension.is_some_and(|extension| extension.eq_ignore_ascii_case("cpk")) && is_file(path)
    };
    let mut archives: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(is_archive)
        .collect();
    archives.sort_by_cached_key(|path| (dedup_key(path), path.to_string_lossy().into_owned()));
    archives
}

fn name_of(archive: &Path) -> String {
    let name = archive.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// The archives of PES 2021's `Data` folder that may hold the databases, the
/// one that overrides the others first.
fn pes_2021_archives(installation: &Path) -> Vec<PathBuf> {
    let archives = archives_in(&installation.join(DATA));
    let begins_with = |archive: &&PathBuf, start: &str| {
        let name = name_of(archive).to_ascii_lowercase();
        name.starts_with(start)
    };
    PES_2021_ARCHIVES
        .iter()
        .flat_map(|start| archives.iter().filter(|path| begins_with(path, start)))
        .cloned()
        .collect()
}

/// Whether a game is installed in `folder`: it has archives where a game has
/// them.
pub fn is_installation(folder: &Path) -> bool {
    !archives_in(&folder.join(DOWNLOAD)).is_empty() || !pes_2021_archives(folder).is_empty()
}

/// The folder the game is installed in, given that one, its `download` or its
/// `Data` folder. A folder that only holds copies of the archives is taken as
/// it is.
pub fn installation(game_root: &Path) -> PathBuf {
    let root = expand_user(game_root);
    let parent = root
        .parent()
        .filter(|_| has_name(&root, DOWNLOAD) || has_name(&root, DATA))
        .filter(|parent| is_installation(parent));
    parent.map_or_else(|| root.clone(), Path::to_path_buf)
}

/// Database archives of one game in precedence order: Football Life's own, any
/// others in its `download` folder, and PES 2021's data packs, the newest
/// first. For PES 2021 those of its `Data` folder follow; what Football Life
/// has there is out of date. Missing roots yield an empty list.
pub fn find_game_cpks(game_root: &Path) -> Vec<PathBuf> {
    let installation = installation(game_root);
    let download = installation.join(DOWNLOAD);
    let mut archives = archives_in(if download.is_dir() {
        &download
    } else {
        &installation
    });
    let others = FOOTBALL_LIFE_ARCHIVES.len();
    let rank = |archive: &PathBuf| {
        let name = name_of(archive);
        let mut own = FOOTBALL_LIFE_ARCHIVES.iter();
        own.position(|own| own.eq_ignore_ascii_case(&name))
            .unwrap_or(others + usize::from(is_numbered(&name)))
    };
    archives.sort_by_cached_key(rank);
    let packs = archives.partition_point(|path| rank(path) <= others);
    archives[packs..].sort_by_cached_key(|path| Reverse(dedup_key(path)));
    let is_football_life = archives.first().is_some_and(|path| rank(path) < others);
    if !is_football_life {
        archives.extend(pes_2021_archives(&installation));
    }
    archives
}

/// Candidate roots in lookup order: the given root, the game-root
/// environment variables, then the usual install parents.
fn candidate_game_roots(
    game_root: Option<&Path>,
    environment: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = game_root.map(Path::to_path_buf).into_iter().collect();
    roots.extend(
        GAME_ROOT_VARIABLES
            .iter()
            .filter_map(|variable| environment(variable))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    );
    for variable in GAME_ROOT_PARENT_VARIABLES {
        let Some(parent) = environment(variable).filter(|value| !value.is_empty()) else {
            continue;
        };
        let parent = PathBuf::from(parent);
        roots.extend(GAME_ROOT_NAMES.iter().map(|folders| {
            let folders = folders.iter();
            folders.fold(parent.clone(), |path, folder| path.join(folder))
        }));
    }
    roots
}

/// First candidate root (see [`candidate_game_roots`]) that has database
/// archives, with `environment` supplying variables (tests inject a map).
pub fn discover_game_cpks_with(
    game_root: Option<&Path>,
    environment: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    for root in candidate_game_roots(game_root, environment) {
        if !seen.insert(dedup_key(&root)) {
            continue;
        }
        let cpks = find_game_cpks(&root);
        if !cpks.is_empty() {
            return cpks;
        }
    }
    Vec::new()
}

/// [`discover_game_cpks_with`] using the process environment.
pub fn discover_game_cpks(game_root: Option<&Path>) -> Vec<PathBuf> {
    discover_game_cpks_with(game_root, &|name| std::env::var_os(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    /// Creates the files below a new folder.
    fn game(files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for file in files {
            touch(&root.path().join(file));
        }
        root
    }

    #[test]
    fn data_extra_precedes_data_s2526_then_the_others() {
        let root = game(&[
            "download/z_other.cpk",
            "download/data_s2526.cpk",
            "download/a_patch2.cpk",
            "download/dt80_x64.cpk",
            "download/data_extra.cpk",
            "download/A_patch1.CPK",
            "download/notes.txt",
            // Football Life still has the original game's files.
            "Data/dt10_x64.cpk",
        ]);
        fs::create_dir(root.path().join("download/sub.cpk")).unwrap();
        assert_eq!(
            names(&find_game_cpks(root.path())),
            [
                "data_extra.cpk",
                "data_s2526.cpk",
                "A_patch1.CPK",
                "a_patch2.cpk",
                "z_other.cpk",
                "dt80_x64.cpk",
            ]
        );
    }

    #[test]
    fn pes_2021_has_its_databases_in_data_and_in_data_packs() {
        let root = game(&[
            "Data/dt00_x64.cpk",
            "Data/dt10_x64.cpk",
            "Data/dt20_x64.cpk",
            "Data/dt36_g4.cpk",
            "download/dt80_100E_x64.cpk",
            "download/dt80_700E_x64.cpk",
            "download/dt80_200E_x64.cpk",
            "download/DpFileList.bin",
            "Settings.exe",
        ]);
        let expected = [
            "dt80_700E_x64.cpk",
            "dt80_200E_x64.cpk",
            "dt80_100E_x64.cpk",
            "dt36_g4.cpk",
            "dt10_x64.cpk",
            "dt00_x64.cpk",
        ];
        for chosen in ["", "Data", "download"] {
            let chosen = root.path().join(chosen);
            assert_eq!(names(&find_game_cpks(&chosen)), expected, "{chosen:?}");
            assert_eq!(installation(&chosen), root.path(), "{chosen:?}");
        }
        assert!(is_installation(root.path()));

        // Without any data pack.
        fs::remove_dir_all(root.path().join("download")).unwrap();
        for chosen in ["", "Data"] {
            let chosen = root.path().join(chosen);
            assert_eq!(names(&find_game_cpks(&chosen)), expected[3..], "{chosen:?}");
        }
        assert!(is_installation(root.path()));
        fs::create_dir(root.path().join("download")).unwrap();
        assert_eq!(names(&find_game_cpks(root.path())), expected[3..]);
    }

    #[test]
    fn accepts_download_dir_or_flat_dir() {
        let root = game(&["download/data_extra.cpk"]);
        let download = root.path().join("download");
        assert_eq!(find_game_cpks(&download).len(), 1);
        assert_eq!(installation(&download), root.path());

        let flat = game(&["data_s2526.cpk"]);
        assert_eq!(names(&find_game_cpks(flat.path())), ["data_s2526.cpk"]);
        assert_eq!(installation(flat.path()), flat.path());
        assert!(!is_installation(flat.path()));
        assert!(find_game_cpks(&flat.path().join("missing")).is_empty());

        // A folder of that name that belongs to no game.
        let other = game(&["Data/notes.txt", "Data/some.cpk"]);
        assert_eq!(
            names(&find_game_cpks(&other.path().join("Data"))),
            ["some.cpk"]
        );
        assert!(!is_installation(other.path()));
    }

    #[test]
    fn discovery_falls_back_to_environment_roots() {
        let empty = tempfile::tempdir().unwrap();
        let env_root = tempfile::tempdir().unwrap();
        touch(&env_root.path().join("download").join("data_extra.cpk"));
        let env_path = env_root.path().as_os_str().to_owned();
        let environment = move |name: &str| (name == "FL_GAME_ROOT").then(|| env_path.clone());

        let found = discover_game_cpks_with(Some(empty.path()), &environment);
        assert_eq!(names(&found), ["data_extra.cpk"]);
        assert!(found[0].starts_with(env_root.path()));
        assert!(discover_game_cpks_with(Some(empty.path()), &|_| None).is_empty());

        let programs = game(&["Steam/steamapps/common/eFootball PES 2021/Data/dt10_x64.cpk"]);
        let programs = programs.path().as_os_str().to_owned();
        let found = discover_game_cpks_with(None, &move |name| {
            (name == "PROGRAMFILES(X86)").then(|| programs.clone())
        });
        assert_eq!(names(&found), ["dt10_x64.cpk"]);
    }

    #[test]
    fn explicit_root_wins_over_environment() {
        let explicit = tempfile::tempdir().unwrap();
        touch(&explicit.path().join("download").join("data_s2526.cpk"));
        let env_root = tempfile::tempdir().unwrap();
        touch(&env_root.path().join("download").join("data_extra.cpk"));
        let env_path = env_root.path().as_os_str().to_owned();
        let found = discover_game_cpks_with(Some(explicit.path()), &move |name| {
            (name == "PES_GAME_ROOT").then(|| env_path.clone())
        });
        assert_eq!(names(&found), ["data_s2526.cpk"]);
    }
}
