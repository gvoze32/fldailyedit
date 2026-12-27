//! Setup screen: choose the save and the game folder (both required), then
//! preview or update.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText, TextEdit, Ui, vec2};
use fl_engine::api::{UpdateParts, UpdateRequest, Window};
use fl_engine::game_coverage::{self, GameCoverage};
use fl_engine::locations::{self, SaveCandidate, SaveFileError, SaveInfo, SaveKind};

use super::Action;
use super::theme::{self, Tone};

/// Result of checking the chosen save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveStatus {
    Empty,
    Checking,
    Ready {
        resolved: PathBuf,
        info: SaveInfo,
    },
    /// Nothing is at that place any more.
    Missing(String),
    Invalid(String),
}

/// Result of checking the chosen game folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameStatus {
    Empty,
    Checking,
    /// Archives with game data; the one the app reads first leads.
    Usable {
        archives: Vec<PathBuf>,
    },
    Unusable,
    /// The folder holds game data, but it lacks players the save needs.
    Mismatch {
        coverage: GameCoverage,
    },
}

/// Why the action buttons are disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    ChooseSave,
    /// A path field shows something else than the path in use.
    PathNotEntered,
    Checking,
    SaveInvalid(String),
    ChooseGameFolder,
    GameFolderInvalid,
    GameFilesMismatch,
    NothingSelected,
}

impl Blocker {
    pub fn text(&self) -> String {
        match self {
            Self::ChooseSave => "Choose your save file to continue.".into(),
            Self::PathNotEntered => "Press Enter to use the path you typed.".into(),
            Self::Checking => "Checking your choices…".into(),
            Self::SaveInvalid(reason) => reason.clone(),
            Self::ChooseGameFolder => {
                "Choose the game folder: the app reads the player and club lists from your game."
                    .into()
            }
            Self::GameFolderInvalid => {
                "The game folder has no game files (.cpk) in its download or Data folder.".into()
            }
            Self::GameFilesMismatch => {
                "The game files do not match this save. See the game folder above.".into()
            }
            Self::NothingSelected => "Tick at least one thing to update.".into(),
        }
    }
}

/// Everything the Setup screen shows and edits.
#[derive(Debug, Clone)]
pub struct SetupState {
    pub save_text: String,
    pub game_text: String,
    pub save_path: Option<PathBuf>,
    pub game_path: Option<PathBuf>,
    pub detected: Vec<SaveCandidate>,
    pub save: SaveStatus,
    pub game: GameStatus,
    /// Which probe's answer is still wanted; older answers are dropped.
    pub generation: u64,
    /// Scroll the game-folder card into view on the next frame.
    pub focus_game_folder: bool,
    /// The user picks the parts below instead of a full update.
    pub custom: bool,
    /// The parts picked when `custom` (kept while a full update is chosen).
    pub parts: UpdateParts,
}

impl SetupState {
    pub fn new(save: Option<PathBuf>, game: Option<PathBuf>) -> Self {
        Self {
            save_text: shown(save.as_deref()),
            game_text: shown(game.as_deref()),
            save_path: save,
            game_path: game,
            detected: Vec::new(),
            save: SaveStatus::Empty,
            game: GameStatus::Empty,
            generation: 0,
            focus_game_folder: false,
            custom: false,
            parts: UpdateParts::FULL,
        }
    }

    pub fn set_save(&mut self, path: Option<PathBuf>) {
        self.save_text = shown(path.as_deref());
        self.save_path = path;
    }

    pub fn set_game(&mut self, path: Option<PathBuf>) {
        self.game_text = shown(path.as_deref());
        self.game_path = path;
    }

    pub fn blockers(&self) -> Vec<Blocker> {
        let mut blockers = Vec::new();
        if typed_path(&self.save_text, self.save_path.as_deref()).is_some()
            || typed_path(&self.game_text, self.game_path.as_deref()).is_some()
        {
            blockers.push(Blocker::PathNotEntered);
        }
        match &self.save {
            SaveStatus::Empty => blockers.push(Blocker::ChooseSave),
            SaveStatus::Checking => blockers.push(Blocker::Checking),
            SaveStatus::Missing(reason) | SaveStatus::Invalid(reason) => {
                blockers.push(Blocker::SaveInvalid(reason.clone()))
            }
            SaveStatus::Ready { .. } => {}
        }
        match &self.game {
            GameStatus::Empty => blockers.push(Blocker::ChooseGameFolder),
            GameStatus::Checking => blockers.push(Blocker::Checking),
            GameStatus::Unusable => blockers.push(Blocker::GameFolderInvalid),
            GameStatus::Mismatch { .. } => blockers.push(Blocker::GameFilesMismatch),
            GameStatus::Usable { .. } => {}
        }
        if self.custom && !self.parts.any() {
            blockers.push(Blocker::NothingSelected);
        }
        blockers.dedup();
        blockers
    }

    /// What the next run updates.
    pub fn chosen_parts(&self) -> UpdateParts {
        if self.custom {
            self.parts
        } else {
            UpdateParts::FULL
        }
    }

    pub fn ready(&self) -> bool {
        self.blockers().is_empty()
    }

    /// The engine request for the current choices, or `None` while blocked.
    pub fn request(&self, dry_run: bool) -> Option<UpdateRequest> {
        if !self.ready() {
            return None;
        }
        let SaveStatus::Ready { resolved, .. } = &self.save else {
            return None;
        };
        let game_root = match (&self.game, &self.game_path) {
            (GameStatus::Usable { .. }, Some(path)) => Some(path.clone()),
            _ => None,
        };
        Some(UpdateRequest {
            edit_path: resolved.clone(),
            output_path: None,
            game_root,
            window: Window::Auto,
            club: None,
            threshold: None,
            allow_overflow_release: true,
            release_policy: None,
            dry_run,
            parts: self.chosen_parts(),
        })
    }
}

/// Check the chosen paths. Reads the save (decrypting it in memory) and
/// looks at the game folder; with both usable it also checks that the game's
/// player list knows the save's players. Never writes.
pub fn probe(save: Option<&Path>, game: Option<&Path>) -> (SaveStatus, GameStatus) {
    let mut game_status = match game {
        None => GameStatus::Empty,
        Some(path) => {
            let folder = locations::check_game_folder(path);
            if folder.is_usable() {
                GameStatus::Usable {
                    archives: folder.archives,
                }
            } else {
                GameStatus::Unusable
            }
        }
    };
    let save_status = match save {
        None => SaveStatus::Empty,
        Some(path) => match locations::resolve_save_file(path, game) {
            Err(error @ SaveFileError::Missing(_)) => SaveStatus::Missing(error.to_string()),
            Err(error) => SaveStatus::Invalid(error.to_string()),
            Ok(resolved) => match locations::inspect_save(&resolved) {
                Err(error) => SaveStatus::Invalid(error.to_string()),
                Ok(info) if !info.problems.is_empty() => SaveStatus::Invalid(format!(
                    "This save failed the integrity check ({} problem{}): {}",
                    info.problems.len(),
                    if info.problems.len() == 1 { "" } else { "s" },
                    info.problems[0]
                )),
                Ok(info) => SaveStatus::Ready { resolved, info },
            },
        },
    };
    if let (SaveStatus::Ready { resolved, .. }, GameStatus::Usable { archives }, Some(game)) =
        (&save_status, &mut game_status, game)
    {
        // Only a readable player list can prove players missing; an archive
        // that cannot be read at all is left to the update, which reports it.
        if let Ok(coverage) = game_coverage::check_game_coverage(resolved, game) {
            if coverage.is_complete() {
                // The archive in use first, so the chip names it.
                if let Some(chosen) = coverage.chosen_archive()
                    && let Some(position) = archives.iter().position(|a| *a == chosen.archive)
                {
                    let first = archives.remove(position);
                    archives.insert(0, first);
                }
            } else if !coverage.archives.is_empty() {
                game_status = GameStatus::Mismatch { coverage };
            }
        }
    }
    (save_status, game_status)
}

pub fn ui(ui: &mut Ui, state: &mut SetupState, actions: &mut Vec<Action>) {
    ui.add_space(6.0);
    ui.label(RichText::new("Update your save").heading().strong());
    ui.label(
        RichText::new(
            "Bring your Football Life 2027, Football Life 2026 or PES 2021 save up to date with real-world transfers.",
        )
        .color(theme::muted(ui)),
    );
    ui.add_space(8.0);
    theme::callout(ui, Tone::Warn, |ui| {
        ui.label(
            RichText::new(
                "Close the game first. A backup of your save is made before anything is written.",
            )
            .strong(),
        );
    });
    ui.add_space(8.0);

    save_card(ui, state, actions);
    ui.add_space(8.0);
    game_card(ui, state, actions);
    ui.add_space(10.0);
    update_choice(ui, state);
    ui.add_space(10.0);

    let blockers = state.blockers();
    let enabled = blockers.is_empty();
    ui.horizontal(|ui| {
        let preview = ui.add_enabled(enabled, theme::secondary_button("Preview changes"));
        if preview
            .on_hover_text("See what would change. Nothing is written.")
            .clicked()
        {
            actions.push(Action::Start { dry_run: true });
        }
        let update = ui.add_enabled(enabled, theme::primary_button(ui, "Update save"));
        if update.clicked() {
            actions.push(Action::Start { dry_run: false });
        }
    });
    if let Some(blocker) = blockers.first() {
        ui.add_space(4.0);
        let tone = match blocker {
            Blocker::Checking | Blocker::ChooseSave => Tone::Muted,
            _ => Tone::Error,
        };
        if matches!(blocker, Blocker::Checking) {
            theme::spinner_chip(ui, &blocker.text());
        } else if tone == Tone::Muted {
            ui.label(RichText::new(blocker.text()).color(theme::muted(ui)));
        } else {
            theme::chip(ui, tone, blocker.text());
        }
    }
}

fn shown(path: Option<&Path>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// What `text` says, if that is not the path in use. Explorer copies paths
/// with quotes around them.
fn typed_path<'a>(text: &'a str, used: Option<&Path>) -> Option<&'a str> {
    let used = shown(used);
    let typed = text.trim().trim_matches('"');
    (text != used && typed != used).then_some(typed)
}

enum PathInput {
    Entered(PathBuf),
    Cleared,
    Browse,
}

/// A path to type, paste or browse for. What was typed counts once the field
/// is left: with Enter, Tab or a click elsewhere.
fn path_field(
    ui: &mut Ui,
    text: &mut String,
    used: Option<&Path>,
    hint: &str,
) -> Option<PathInput> {
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 110.0).max(120.0);
        let edit = ui.add(
            TextEdit::singleline(text)
                .desired_width(width)
                .hint_text(hint)
                .margin(vec2(8.0, 6.0)),
        );
        let browse = theme::secondary_button("Browse…").min_size(vec2(96.0, 30.0));
        if ui.add(browse).clicked() {
            return Some(PathInput::Browse);
        }
        match typed_path(text, used).filter(|_| edit.lost_focus())? {
            "" => Some(PathInput::Cleared),
            path => Some(PathInput::Entered(PathBuf::from(path))),
        }
    })
    .inner
}

fn save_card(ui: &mut Ui, state: &mut SetupState, actions: &mut Vec<Action>) {
    theme::card(ui, |ui| {
        theme::step_title(ui, 1, "Your save", None);
        ui.add_space(4.0);

        let mut picked = None;
        if !state.detected.is_empty() {
            let selected = state.save_path.clone();
            let detected = state.detected.clone();
            let labels = candidate_labels(&detected);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Found on this PC:").color(theme::muted(ui)));
                for (candidate, label) in detected.iter().zip(labels) {
                    let is_selected = selected.as_deref() == Some(candidate.edit_file.as_path());
                    let radio = ui
                        .radio(is_selected, label)
                        .on_hover_text(candidate.edit_file.display().to_string());
                    if radio.clicked() {
                        picked = Some(candidate.edit_file.clone());
                    }
                }
            });
            ui.add_space(2.0);
        }

        let used = state.save_path.as_deref();
        let typed = path_field(ui, &mut state.save_text, used, "Path to EDIT00000000");
        // A click on one of the saves also leaves the field, whatever it says.
        match picked.map(PathInput::Entered).or(typed) {
            Some(PathInput::Entered(path)) => actions.push(Action::SaveChosen(path)),
            Some(PathInput::Cleared) => actions.push(Action::SaveCleared),
            Some(PathInput::Browse) => actions.push(Action::BrowseSave),
            None => {}
        }
        ui.add_space(2.0);
        save_status(ui, state);
    });
}

/// Short radio labels for the detected saves: the game, plus the save folder
/// for PES 2021 (which allows several), plus a counter for any repeat.
fn candidate_labels(detected: &[SaveCandidate]) -> Vec<String> {
    let bases: Vec<String> = detected
        .iter()
        .map(|candidate| {
            let name = candidate.family.game_name();
            let folder = (candidate.family == locations::SaveFamily::Pes2021)
                .then(|| {
                    candidate
                        .edit_file
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                })
                .flatten();
            match folder {
                Some(folder) => format!("{name} ({})", folder.to_string_lossy()),
                None => name.to_owned(),
            }
        })
        .collect();
    bases
        .iter()
        .enumerate()
        .map(|(index, base)| {
            let earlier = bases[..index].iter().filter(|b| *b == base).count();
            if earlier == 0 {
                base.clone()
            } else {
                format!("{base} ({})", earlier + 1)
            }
        })
        .collect()
}

fn save_status(ui: &mut Ui, state: &SetupState) {
    match &state.save {
        SaveStatus::Empty => {
            if state.detected.is_empty() {
                ui.label(
                    RichText::new("No save was found automatically. Use Browse to pick it.")
                        .color(theme::muted(ui)),
                );
            }
        }
        SaveStatus::Checking => theme::spinner_chip(ui, "Reading the save…"),
        SaveStatus::Missing(reason) | SaveStatus::Invalid(reason) => {
            theme::chip(ui, Tone::Error, reason.clone())
        }
        SaveStatus::Ready { info, .. } => theme::chip(
            ui,
            Tone::Ok,
            format!(
                "{} save · {} clubs · {} players",
                info.kind.game_name(),
                info.clubs,
                fl_save::catalog::with_separators(info.players)
            ),
        ),
    }
}

/// "Full update" by default; unticking it reveals the individual parts.
fn update_choice(ui: &mut Ui, state: &mut SetupState) {
    let mut full = !state.custom;
    ui.horizontal(|ui| {
        ui.checkbox(&mut full, RichText::new("Full update").strong());
        let note = if full {
            "recommended: transfers, numbers, captains, formations, tactics, lineups and leagues"
        } else {
            "choose what to update"
        };
        ui.label(RichText::new(note).small().color(theme::muted(ui)));
    });
    state.custom = !full;
    if full {
        return;
    }

    let parts = &mut state.parts;
    let options: [(&mut bool, &str, &str); 7] = [
        (
            &mut parts.transfers,
            "Transfers",
            "Signings, releases, loans and loan returns.",
        ),
        (
            &mut parts.shirt_numbers,
            "Shirt numbers",
            "Squad numbers from the clubs' current squads.",
        ),
        (&mut parts.captains, "Captains", "Club captains."),
        (
            &mut parts.leagues,
            "League teams",
            "Move promoted and relegated clubs to their current league. Start a new career afterwards.",
        ),
        (
            &mut parts.formations,
            "Formations",
            "Each club's formation from its latest match.",
        ),
        (
            &mut parts.tactics,
            "Tactics",
            "Attacking and defensive style based on how each club plays.",
        ),
        (
            &mut parts.lineups,
            "Starting XI and bench",
            "The best-rated player for each position starts.",
        ),
    ];
    ui.indent("update_parts", |ui| {
        egui::Grid::new("update_parts_grid")
            .num_columns(4)
            .spacing(vec2(24.0, 4.0))
            .show(ui, |ui| {
                for (index, (value, label, hint)) in options.into_iter().enumerate() {
                    ui.checkbox(value, label).on_hover_text(hint);
                    if index == 3 {
                        ui.end_row();
                    }
                }
            });
    });
}

fn game_card(ui: &mut Ui, state: &mut SetupState, actions: &mut Vec<Action>) {
    theme::card(ui, |ui| {
        if std::mem::take(&mut state.focus_game_folder) {
            ui.scroll_to_cursor(Some(egui::Align::Center));
        }
        theme::step_title(ui, 2, "Game folder", Some(("Required", Tone::Warn)));
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Where the game is installed (the folder with the download folder). Player and club lists are read from it.",
            )
            .color(theme::muted(ui)),
        );
        ui.add_space(2.0);
        let used = state.game_path.as_deref();
        let hint = "e.g. D:\\Games\\Football Life 2027";
        match path_field(ui, &mut state.game_text, used, hint) {
            Some(PathInput::Entered(path)) => actions.push(Action::GameChosen(path)),
            Some(PathInput::Cleared) => actions.push(Action::GameCleared),
            Some(PathInput::Browse) => actions.push(Action::BrowseGame),
            None => {}
        }
        ui.add_space(2.0);
        match &state.game {
            GameStatus::Empty => {
                theme::chip(ui, Tone::Warn, "Not chosen yet");
            }
            GameStatus::Checking => theme::spinner_chip(ui, "Looking for the game files…"),
            GameStatus::Unusable => theme::chip(
                ui,
                Tone::Error,
                "No game files (.cpk) found in the download or Data folder here.",
            ),
            GameStatus::Usable { archives } => {
                let first = archives
                    .first()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                theme::chip(ui, Tone::Ok, format!("Game files found ({first})"));
            }
            GameStatus::Mismatch { coverage } => {
                let pes_2021 = matches!(
                    &state.save,
                    SaveStatus::Ready { info, .. } if info.kind == SaveKind::Pes2021
                );
                theme::chip(ui, Tone::Error, coverage.problem(pes_2021));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(kind: SaveKind) -> SaveStatus {
        SaveStatus::Ready {
            resolved: "C:/save/EDIT00000000".into(),
            info: SaveInfo {
                kind,
                game_version: String::new(),
                teams: 10,
                clubs: 8,
                players: 100,
                problems: Vec::new(),
            },
        }
    }

    #[test]
    fn every_save_needs_a_usable_game_folder() {
        let mut state = SetupState::new(None, None);
        assert_eq!(
            state.blockers(),
            [Blocker::ChooseSave, Blocker::ChooseGameFolder]
        );
        assert!(state.request(false).is_none());

        for kind in [
            SaveKind::FootballLife27,
            SaveKind::FootballLife26,
            SaveKind::Pes2021,
        ] {
            state.save = ready(kind);
            state.game = GameStatus::Empty;
            assert_eq!(state.blockers(), [Blocker::ChooseGameFolder]);
            assert!(state.request(false).is_none());
            state.game = GameStatus::Unusable;
            assert_eq!(state.blockers(), [Blocker::GameFolderInvalid]);
            assert!(!state.ready());
            state.game = GameStatus::Checking;
            assert_eq!(state.blockers(), [Blocker::Checking]);
        }

        state.save = ready(SaveKind::FootballLife26);
        state.set_game(Some("D:/Games/FL".into()));
        state.game = GameStatus::Usable {
            archives: vec!["D:/Games/FL/download/data_extra.cpk".into()],
        };
        assert!(state.ready());
        let request = state.request(true).unwrap();
        assert!(request.dry_run);
        assert_eq!(request.game_root.as_deref(), Some(Path::new("D:/Games/FL")));
        assert!(
            request.output_path.is_none(),
            "the app always updates in place"
        );
    }

    #[test]
    fn a_path_is_typed_when_it_says_something_else_than_the_one_in_use() {
        let used = Some(Path::new("/saves/EDIT00000000"));
        assert_eq!(typed_path("/saves/EDIT00000000", used), None);
        assert_eq!(typed_path("\"/saves/EDIT00000000\" ", used), None);
        assert_eq!(typed_path(" /saves/other", used), Some("/saves/other"));
        assert_eq!(typed_path("", used), Some(""));
        assert_eq!(typed_path(" ", None), None);
        // Browse may bring a folder whose name ends in a space.
        assert_eq!(
            typed_path("/saves/mine ", Some(Path::new("/saves/mine "))),
            None
        );
    }

    #[test]
    fn full_update_ignores_the_stored_custom_choice_and_custom_needs_one_part() {
        let mut state = SetupState::new(None, None);
        state.save = ready(SaveKind::FootballLife26);
        state.set_game(Some("D:/Games/FL".into()));
        state.game = GameStatus::Usable {
            archives: vec!["D:/Games/FL/download/data_extra.cpk".into()],
        };
        state.parts = UpdateParts {
            captains: true,
            ..UpdateParts::NONE
        };
        assert_eq!(state.request(false).unwrap().parts, UpdateParts::FULL);

        state.custom = true;
        assert_eq!(state.request(false).unwrap().parts, state.parts);
        state.parts.captains = false;
        assert_eq!(state.blockers(), [Blocker::NothingSelected]);
        assert!(state.request(false).is_none());
    }

    #[test]
    fn probe_reports_unreadable_saves_and_missing_files_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("EDIT00000000");
        std::fs::write(&garbage, b"nope").unwrap();
        let (save, game) = probe(Some(&garbage), None);
        assert!(matches!(save, SaveStatus::Invalid(_)));
        assert_eq!(game, GameStatus::Empty);
        let (save, _) = probe(Some(&dir.path().join("missing")), None);
        assert!(matches!(save, SaveStatus::Missing(text) if text.contains("does not exist")));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(probe(None, None), (SaveStatus::Empty, GameStatus::Empty));
    }

    #[test]
    fn a_game_folder_that_lacks_the_save_players_blocks_the_update() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let save = std::env::var_os("FL_TEST_BASE_SAVE").map_or_else(
            || root.join("testdata/local/base/EDIT00000000"),
            PathBuf::from,
        );
        let older = root.join("reference/data_s2526.cpk");
        if !save.is_file() || !older.is_file() {
            eprintln!("skipping: base save or reference/data_s2526.cpk not present");
            return;
        }
        let game = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(game.path().join("download")).unwrap();
        std::fs::copy(&older, game.path().join("download/data_s2526.cpk")).unwrap();

        let (save_status, game_status) = probe(Some(&save), Some(game.path()));
        let SaveStatus::Ready { info, .. } = &save_status else {
            panic!("{save_status:?}");
        };
        assert!(info.players > 1000);
        let GameStatus::Mismatch { coverage } = &game_status else {
            panic!("{game_status:?}");
        };
        let problem = coverage.problem(info.kind == SaveKind::Pes2021);
        assert!(problem.contains("data_extra.cpk was not found"));

        let mut state = SetupState::new(Some(save), Some(game.path().to_path_buf()));
        state.save = save_status;
        state.game = game_status;
        assert_eq!(state.blockers(), [Blocker::GameFilesMismatch]);
        assert!(state.request(true).is_none());
    }
}
