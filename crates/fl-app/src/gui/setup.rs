//! Setup screen: choose the save and the game folder (both required), then
//! preview or update.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText, TextEdit, Ui, vec2};
use fl_engine::api::{Championship, UpdateParts, UpdateRequest, Window};
use fl_engine::game_coverage::{self, GameCoverage};
use fl_engine::locations::{self, SaveCandidate, SaveInfo};

use super::Action;
use super::theme::{self, Tone};

/// Result of checking the chosen save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveStatus {
    Empty,
    Checking,
    Ready { resolved: PathBuf, info: SaveInfo },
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
    Checking,
    SaveInvalid(String),
    ChooseGameFolder,
    GameFolderInvalid,
    GameFilesMismatch,
    NothingSelected,
    NoChampionshipSelected,
}

impl Blocker {
    pub fn text(&self) -> String {
        match self {
            Self::ChooseSave => "Choose your save file to continue.".into(),
            Self::Checking => "Checking your choices…".into(),
            Self::SaveInvalid(reason) => reason.clone(),
            Self::ChooseGameFolder => {
                "Choose the game folder: the app reads the player and club lists from your game."
                    .into()
            }
            Self::GameFolderInvalid => {
                "The game folder has no data_extra.cpk or data_s2526.cpk in its download folder."
                    .into()
            }
            Self::GameFilesMismatch => {
                "The game files do not match this save. See the game folder above.".into()
            }
            Self::NothingSelected => "Tick at least one thing to update.".into(),
            Self::NoChampionshipSelected => "Tick at least one championship to update.".into(),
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
    /// Championships (league divisions) of the chosen save, loaded early.
    pub championships: Vec<Championship>,
    /// One flag per championship; all selected by default.
    pub selected_championships: Vec<bool>,
    pub championships_open: bool,
    pub championships_loading: bool,
    pub championships_error: Option<String>,
}

impl SetupState {
    pub fn new(save: Option<PathBuf>, game: Option<PathBuf>) -> Self {
        let text = |path: &Option<PathBuf>| {
            path.as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        };
        Self {
            save_text: text(&save),
            game_text: text(&game),
            save_path: save,
            game_path: game,
            detected: Vec::new(),
            save: SaveStatus::Empty,
            game: GameStatus::Empty,
            generation: 0,
            focus_game_folder: false,
            custom: false,
            parts: UpdateParts::FULL,
            championships: Vec::new(),
            selected_championships: Vec::new(),
            championships_open: false,
            championships_loading: false,
            championships_error: None,
        }
    }

    pub fn set_save(&mut self, path: Option<PathBuf>) {
        self.save_text = path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.save_path = path;
    }

    pub fn set_game(&mut self, path: Option<PathBuf>) {
        self.game_text = path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.game_path = path;
    }

    pub fn blockers(&self) -> Vec<Blocker> {
        let mut blockers = Vec::new();
        match &self.save {
            SaveStatus::Empty => blockers.push(Blocker::ChooseSave),
            SaveStatus::Checking => blockers.push(Blocker::Checking),
            SaveStatus::Invalid(reason) => blockers.push(Blocker::SaveInvalid(reason.clone())),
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
        if !self.championships.is_empty()
            && self.selected_championships.len() == self.championships.len()
            && self
                .selected_championships
                .iter()
                .all(|selected| !*selected)
        {
            blockers.push(Blocker::NoChampionshipSelected);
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

    /// Selected championship indices, or `None` when every championship is
    /// selected (or the list is not available yet).
    pub fn chosen_championships(&self) -> Option<Vec<usize>> {
        if self.championships.is_empty()
            || self.selected_championships.len() != self.championships.len()
            || self.selected_championships.iter().all(|selected| *selected)
        {
            return None;
        }
        Some(
            self.championships
                .iter()
                .zip(&self.selected_championships)
                .filter_map(|(championship, selected)| selected.then_some(championship.index))
                .collect(),
        )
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
            championships: self.chosen_championships(),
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
    championships_choice(ui, state);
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

fn save_card(ui: &mut Ui, state: &mut SetupState, actions: &mut Vec<Action>) {
    theme::card(ui, |ui| {
        theme::step_title(ui, 1, "Your save", None);
        ui.add_space(4.0);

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
                    if radio.clicked() && !is_selected {
                        actions.push(Action::SaveChosen(candidate.edit_file.clone()));
                    }
                }
            });
            ui.add_space(2.0);
        }

        ui.horizontal(|ui| {
            let width = (ui.available_width() - 110.0).max(120.0);
            let edit = ui.add(
                TextEdit::singleline(&mut state.save_text)
                    .desired_width(width)
                    .hint_text("Path to EDIT00000000")
                    .margin(vec2(8.0, 6.0)),
            );
            if edit.lost_focus() && edit.changed() {
                let text = state.save_text.trim().trim_matches('"');
                actions.push(if text.is_empty() {
                    Action::SaveCleared
                } else {
                    Action::SaveChosen(PathBuf::from(text))
                });
            }
            if ui
                .add(theme::secondary_button("Browse…").min_size(vec2(96.0, 30.0)))
                .clicked()
            {
                actions.push(Action::BrowseSave);
            }
        });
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
        SaveStatus::Invalid(reason) => theme::chip(ui, Tone::Error, reason.clone()),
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

/// Collapsed championship picker: all selected by default, expand to choose a
/// subset of the save's leagues.
fn championships_choice(ui: &mut Ui, state: &mut SetupState) {
    if state.championships_loading {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(14.0).color(theme::accent(ui)));
            ui.label(RichText::new("Loading championships…").color(theme::muted(ui)));
        });
        return;
    }
    if let Some(error) = &state.championships_error {
        ui.label(
            RichText::new(format!(
                "Championships unavailable; all will be updated ({error})"
            ))
            .small()
            .color(theme::muted(ui)),
        );
        return;
    }
    if state.championships.is_empty() {
        return;
    }
    let selected = state
        .selected_championships
        .iter()
        .filter(|selected| **selected)
        .count();
    let summary = if selected == state.championships.len() {
        format!("Championships (all {})", state.championships.len())
    } else {
        format!(
            "Championships ({selected} of {})",
            state.championships.len()
        )
    };
    let header = egui::CollapsingHeader::new(RichText::new(summary).strong())
        .id_salt("championships_picker")
        .open(Some(state.championships_open))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.small_button("Select all").clicked() {
                    state.selected_championships.fill(true);
                }
                if ui.small_button("Clear").clicked() {
                    state.selected_championships.fill(false);
                }
            });
            for (championship, selected) in state
                .championships
                .iter()
                .zip(state.selected_championships.iter_mut())
            {
                let country = if championship.country.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", championship.country)
                };
                let label = format!(
                    "{}{country} ({} clubs)",
                    championship.name, championship.clubs
                );
                ui.checkbox(selected, label);
            }
        });
    if header.header_response.clicked() {
        state.championships_open = !state.championships_open;
    }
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
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 110.0).max(120.0);
            let edit = ui.add(
                TextEdit::singleline(&mut state.game_text)
                    .desired_width(width)
                    .hint_text("e.g. D:\\Games\\Football Life 2027")
                    .margin(vec2(8.0, 6.0)),
            );
            if edit.lost_focus() && edit.changed() {
                let text = state.game_text.trim().trim_matches('"');
                actions.push(if text.is_empty() {
                    Action::GameCleared
                } else {
                    Action::GameChosen(PathBuf::from(text))
                });
            }
            if ui
                .add(theme::secondary_button("Browse…").min_size(vec2(96.0, 30.0)))
                .clicked()
            {
                actions.push(Action::BrowseGame);
            }
        });
        ui.add_space(2.0);
        match &state.game {
            GameStatus::Empty => {
                theme::chip(ui, Tone::Warn, "Not chosen yet");
            }
            GameStatus::Checking => theme::spinner_chip(ui, "Looking for the game files…"),
            GameStatus::Unusable => theme::chip(
                ui,
                Tone::Error,
                "No data_extra.cpk or data_s2526.cpk found in the download folder here.",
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
                theme::chip(ui, Tone::Error, coverage.problem());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_engine::locations::SaveKind;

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
        state.game_path = Some("D:/Games/FL".into());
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
    fn full_update_ignores_the_stored_custom_choice_and_custom_needs_one_part() {
        let mut state = SetupState::new(None, None);
        state.save = ready(SaveKind::FootballLife26);
        state.game_path = Some("D:/Games/FL".into());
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
    fn championships_default_to_all_and_a_subset_filters_the_request() {
        let mut state = SetupState::new(None, None);
        state.save = ready(SaveKind::FootballLife26);
        state.game_path = Some("D:/Games/FL".into());
        state.game = GameStatus::Usable {
            archives: vec!["D:/Games/FL/download/data_extra.cpk".into()],
        };
        state.championships = vec![
            Championship {
                index: 0,
                name: "Premier League".into(),
                country: "ENG".into(),
                clubs: 20,
            },
            Championship {
                index: 1,
                name: "Serie A".into(),
                country: "ITA".into(),
                clubs: 20,
            },
        ];
        state.selected_championships = vec![true, true];
        assert_eq!(state.request(false).unwrap().championships, None);

        state.selected_championships = vec![false, true];
        assert_eq!(state.request(false).unwrap().championships, Some(vec![1]));
        assert!(state.ready());

        state.selected_championships = vec![false, false];
        assert_eq!(state.blockers(), [Blocker::NoChampionshipSelected]);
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
        assert!(matches!(save, SaveStatus::Invalid(text) if text.contains("does not exist")));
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
        assert!(coverage.problem().contains("data_extra.cpk was not found"));

        let mut state = SetupState::new(Some(save), Some(game.path().to_path_buf()));
        state.save = save_status;
        state.game = game_status;
        assert_eq!(state.blockers(), [Blocker::GameFilesMismatch]);
        assert!(state.request(true).is_none());
    }
}
