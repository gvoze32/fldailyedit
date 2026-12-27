//! End-to-end GUI flows against a scripted engine (no window, no network).

mod common;

use std::time::Duration;

use common::*;
use eframe::egui::{self, Key};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use fl_app::gui::result::Kind;
use fl_app::gui::setup::{GameStatus, SaveStatus};
use fl_app::gui::{Action, App, Screen};
use fl_app::scripted::{Gate, ScriptedEngine, Step};
use fl_engine::api::{ChangeCounts, ErrorCode, Outcome, Stage, UpdateError, UpdateResult};
use fl_engine::locations::{SaveCandidate, SaveFamily, SaveKind};

fn updated() -> UpdateResult {
    UpdateResult {
        target_path: "C:/Users/Me/save/EDIT00000000".into(),
        outcome: Outcome::Updated,
        backup_path: Some("C:/Users/Me/AppData/Local/FLDailyEdit/backups/EDIT00000000.bak".into()),
        counts: ChangeCounts {
            transfers: 4,
            ..ChangeCounts::default()
        },
        report_paths: vec!["C:/reports/transfer_summary.md".into()],
        ..UpdateResult::default()
    }
}

fn step(stage: Stage, message: &str, current: u32, total: u32) -> Step {
    ScriptedEngine::step(stage, message, current, total)
}

#[test]
fn reference_save_is_recognized_and_remembered() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    choose_reference_save(&mut fx.app, &save);
    let SaveStatus::Ready { info, .. } = &fx.app.setup().save else {
        panic!("not ready")
    };
    assert_eq!(info.kind, SaveKind::FootballLife26);
    let request = fx.app.setup().request(false).unwrap();
    assert_eq!(request.game_root, Some(fake_game_folder()));

    // The choice is persisted for the next launch.
    let settings = std::fs::read_to_string(fx.state_dir.path().join("settings.json")).unwrap();
    assert!(settings.contains("EDIT00000000"), "{settings}");
}

#[test]
fn garbage_and_missing_saves_block_the_buttons_with_a_reason() {
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    let garbage = fx.state_dir.path().join("EDIT00000000");
    std::fs::write(&garbage, b"not a save").unwrap();
    fx.app.dispatch(Action::SaveChosen(garbage));
    wait_until(&mut fx.app, "check", |app| {
        matches!(app.setup().save, SaveStatus::Invalid(_))
    });
    assert!(!fx.app.setup().ready());
    fx.app.dispatch(Action::Start { dry_run: false });
    assert!(
        matches!(fx.app.screen(), Screen::Setup),
        "a blocked start must do nothing"
    );
}

#[test]
fn a_valid_save_alone_cannot_start_without_a_game_folder() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    fx.app.dispatch(Action::SaveChosen(save));
    wait_until(&mut fx.app, "save check", |app| {
        matches!(app.setup().save, SaveStatus::Ready { .. })
    });
    assert!(!fx.app.setup().ready());
    assert!(fx.app.setup().request(false).is_none());
    fx.app.dispatch(Action::Start { dry_run: false });
    assert!(
        matches!(fx.app.screen(), Screen::Setup),
        "a blocked start must do nothing"
    );
}

#[test]
fn browse_buttons_use_the_platform_pickers() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    *fx.platform.save.lock().unwrap() = Some(save.clone());
    *fx.platform.folder.lock().unwrap() = Some(fx.state_dir.path().into());
    fx.app.dispatch(Action::BrowseSave);
    fx.app.dispatch(Action::BrowseGame);
    assert_eq!(fx.app.setup().save_path.as_deref(), Some(save.as_path()));
    // An empty folder is reported, not accepted.
    wait_until(&mut fx.app, "game check", |app| {
        app.setup().game == GameStatus::Unusable
    });
}

#[test]
fn game_folder_inside_the_save_guard_is_rejected() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    let game = fx.state_dir.path().join("PES 2021");
    std::fs::create_dir_all(game.join("download")).unwrap();
    std::fs::write(game.join("download/data_extra.cpk"), b"x").unwrap();
    std::fs::copy(&save, game.join("EDIT00000000")).unwrap();
    fx.app.dispatch(Action::GameChosen(game.clone()));
    fx.app
        .dispatch(Action::SaveChosen(game.join("EDIT00000000")));
    wait_until(&mut fx.app, "check", |app| {
        matches!(app.setup().save, SaveStatus::Invalid(_))
    });
    let SaveStatus::Invalid(reason) = &fx.app.setup().save else {
        unreachable!()
    };
    assert!(reason.contains("inside the game installation"), "{reason}");
}

#[test]
fn preview_ends_on_a_result_screen_with_an_update_now_path() {
    let Some(save) = reference_save() else {
        return;
    };
    let preview = UpdateResult {
        outcome: Outcome::Preview,
        ..updated()
    };
    let engine = ScriptedEngine::new(vec![step(Stage::Fetching, "Fetching", 1, 2)], Ok(preview));
    let mut fx = fixture(engine);
    choose_reference_save(&mut fx.app, &save);
    fx.app.dispatch(Action::Start { dry_run: true });
    assert!(matches!(fx.app.screen(), Screen::Running));
    wait_until(&mut fx.app, "result", on_result_screen);
    let view = fx.app.result().unwrap();
    assert_eq!(view.kind, Kind::Preview);
    assert!(view.request.dry_run);

    // "Update now" re-runs the same request for real.
    fx.app.dispatch(Action::UpdateAfterPreview);
    assert!(matches!(fx.app.screen(), Screen::Running));
    wait_until(&mut fx.app, "second result", on_result_screen);
    assert!(!fx.app.result().unwrap().request.dry_run);
}

#[test]
fn cancel_before_commit_stops_the_run() {
    let Some(save) = reference_save() else {
        return;
    };
    let gate = Gate::new();
    let engine = ScriptedEngine::new(
        vec![
            step(Stage::Fetching, "Fetching Chelsea", 1, 20),
            Step::Pause(Stage::Fetching, gate),
            Step::BeginCommit,
            step(Stage::Committing, "Writing", 0, 0),
        ],
        Ok(updated()),
    );
    let mut fx = fixture(engine);
    choose_reference_save(&mut fx.app, &save);
    fx.app.dispatch(Action::Start { dry_run: false });
    wait_until(&mut fx.app, "fetching", |app| app.running());
    std::thread::sleep(Duration::from_millis(50));
    fx.app.poll();
    assert!(!fx.app.committing());

    fx.app.dispatch(Action::Cancel);
    wait_until(&mut fx.app, "result", on_result_screen);
    let view = fx.app.result().unwrap();
    assert_eq!(view.kind, Kind::Cancelled);
    assert_eq!(view.error().unwrap().code, ErrorCode::Cancelled);
    assert!(view.error_copy().unwrap().save_untouched);
}

#[test]
fn cancel_is_ignored_once_the_commit_has_started() {
    let Some(save) = reference_save() else {
        return;
    };
    let gate = Gate::new();
    let engine = ScriptedEngine::new(
        vec![
            step(Stage::Fetching, "Fetching", 1, 1),
            Step::BeginCommit,
            step(Stage::Committing, "Writing the save", 0, 0),
            Step::Pause(Stage::Committing, gate.clone()),
            Step::Checkpoint(Stage::Committing),
            step(Stage::Complete, "Done", 0, 0),
        ],
        Ok(updated()),
    );
    let mut fx = fixture(engine);
    choose_reference_save(&mut fx.app, &save);
    fx.app.dispatch(Action::Start { dry_run: false });
    wait_until(&mut fx.app, "commit", |app| app.committing());

    fx.app.dispatch(Action::Cancel);
    std::thread::sleep(Duration::from_millis(100));
    fx.app.poll();
    assert!(fx.app.running(), "the commit must not be interrupted");
    assert!(fx.app.committing());

    gate.open();
    wait_until(&mut fx.app, "result", on_result_screen);
    assert_eq!(fx.app.result().unwrap().kind, Kind::Updated);
}

#[test]
fn missing_database_failure_leads_back_to_the_game_folder_picker() {
    let Some(save) = reference_save() else {
        return;
    };
    let engine = ScriptedEngine::new(
        vec![step(Stage::Validating, "Reading save", 0, 0)],
        Err(UpdateError {
            code: ErrorCode::NativeDatabaseMissing,
            stage: Some(Stage::Validating),
            message: "Player.bin not found".into(),
        }),
    );
    let mut fx = fixture(engine);
    choose_reference_save(&mut fx.app, &save);
    fx.app.dispatch(Action::Start { dry_run: false });
    wait_until(&mut fx.app, "result", on_result_screen);
    let view = fx.app.result().unwrap();
    assert_eq!(view.kind, Kind::Failed);
    assert!(view.error_copy().unwrap().needs_game_folder);
    assert!(
        fx.app
            .diagnostics_text()
            .unwrap()
            .contains("NativeDatabaseMissing")
    );

    *fx.platform.folder.lock().unwrap() = Some(fx.state_dir.path().into());
    fx.app.dispatch(Action::ChooseGameFolderAfterFailure);
    assert!(matches!(fx.app.screen(), Screen::Setup));
    assert_eq!(
        fx.app.setup().game_path.as_deref(),
        Some(fx.state_dir.path())
    );
}

#[test]
fn engine_panic_becomes_an_error_result_not_a_hang() {
    let Some(save) = reference_save() else {
        return;
    };
    struct Panics;
    impl fl_app::engine::Engine for Panics {
        fn run(
            &self,
            _: &fl_engine::api::UpdateRequest,
            _: &fl_engine::api::Environment,
            _: &mut dyn FnMut(fl_engine::api::Progress),
            _: &fl_engine::api::CancelToken,
        ) -> Result<UpdateResult, UpdateError> {
            panic!("boom");
        }
        fn recent_log(&self, _: &fl_engine::api::Environment, _: usize) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }
    let state_dir = tempfile::tempdir().unwrap();
    let mut app = fl_app::gui::App::new(fl_app::gui::Services {
        engine: std::sync::Arc::new(Panics),
        env: fl_engine::api::Environment {
            state_dir: state_dir.path().into(),
        },
        platform: std::sync::Arc::new(FakePlatform::default()),
        update_backend: std::sync::Arc::new(NoUpdates),
        silent_update_check: false,
        detect: std::sync::Arc::new(|| (Vec::new(), None)),
    });
    choose_reference_save(&mut app, &save);
    app.dispatch(Action::Start { dry_run: false });
    wait_until(&mut app, "result", on_result_screen);
    let view = app.result().unwrap();
    assert_eq!(view.error().unwrap().code, ErrorCode::Internal);
    assert!(view.error().unwrap().message.contains("boom"));
}

#[test]
fn result_buttons_open_the_right_places() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(updated())));
    choose_reference_save(&mut fx.app, &save);
    fx.app.dispatch(Action::Start { dry_run: false });
    wait_until(&mut fx.app, "result", on_result_screen);
    for action in [
        Action::OpenSaveFolder,
        Action::OpenBackup,
        Action::OpenReport,
    ] {
        fx.app.dispatch(action);
    }
    let opened = fx.platform.opened.lock().unwrap().clone();
    assert_eq!(
        opened,
        [
            "reveal C:/Users/Me/save/EDIT00000000",
            "reveal C:/Users/Me/AppData/Local/FLDailyEdit/backups/EDIT00000000.bak",
            "open C:/reports/transfer_summary.md",
        ]
    );
    fx.app.dispatch(Action::BackToSetup);
    assert!(matches!(fx.app.screen(), Screen::Setup));
}

#[test]
fn remembered_choices_survive_a_restart() {
    let Some(save) = reference_save() else {
        return;
    };
    let mut fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    choose_reference_save(&mut fx.app, &save);
    let dir = fx.state_dir.path().to_path_buf();
    let settings = fl_app::settings::Settings::load(&dir);
    assert_eq!(settings.save_path.as_deref(), Some(save.as_path()));
    let again = fl_app::gui::App::new(fl_app::gui::Services {
        engine: std::sync::Arc::new(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default()))),
        env: fl_engine::api::Environment { state_dir: dir },
        platform: std::sync::Arc::new(FakePlatform::default()),
        update_backend: std::sync::Arc::new(NoUpdates),
        silent_update_check: false,
        detect: std::sync::Arc::new(|| (Vec::new(), None)),
    });
    assert_eq!(again.setup().save_path.as_deref(), Some(save.as_path()));
}

/// Type `text` into the save (0) or game folder (1) field.
fn type_path(harness: &mut Harness<'_, App>, field: usize, text: &str) {
    let fields: Vec<_> = harness
        .get_all_by_role(egui::accesskit::Role::TextInput)
        .collect();
    fields[field].focus();
    fields[field].type_text(text);
    harness.run_steps(3);
}

#[test]
fn typed_paths_are_used_once_the_field_is_left() {
    let fx = fixture(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default())));
    let save = fx.state_dir.path().join("EDIT00000000");
    let game = fake_game_folder();
    let mut harness = Harness::builder().build_ui_state(|ui, app: &mut App| app.show(ui), fx.app);

    type_path(&mut harness, 0, &format!("\"{}\"", save.display()));
    assert!(
        harness.state().setup().request(false).is_none(),
        "a half-typed path must not start anything"
    );
    harness.key_press(Key::Tab);
    harness.run_steps(3);
    assert_eq!(
        harness.state().setup().save_path.as_deref(),
        Some(save.as_path())
    );

    type_path(&mut harness, 1, &game.display().to_string());
    harness.key_press(Key::Enter);
    harness.run_steps(3);
    assert_eq!(
        harness.state().setup().game_path.as_deref(),
        Some(game.as_path())
    );
    wait_until(harness.state_mut(), "both checks", |app| {
        matches!(app.setup().save, SaveStatus::Missing(_))
            && matches!(app.setup().game, GameStatus::Usable { .. })
    });
}

/// The app after a restart, with a remembered save and game folder.
fn restarted(
    state_dir: &std::path::Path,
    save: &std::path::Path,
    game: &std::path::Path,
    detect: fl_app::gui::Detect,
) -> App {
    let settings = fl_app::settings::Settings {
        save_path: Some(save.to_owned()),
        game_root: Some(game.to_owned()),
        ..fl_app::settings::Settings::default()
    };
    settings.save(state_dir).unwrap();
    App::new(fl_app::gui::Services {
        engine: std::sync::Arc::new(ScriptedEngine::new(Vec::new(), Ok(UpdateResult::default()))),
        env: fl_engine::api::Environment {
            state_dir: state_dir.to_owned(),
        },
        platform: std::sync::Arc::new(FakePlatform::default()),
        update_backend: std::sync::Arc::new(NoUpdates),
        silent_update_check: false,
        detect,
    })
}

#[test]
fn remembered_places_that_are_gone_give_way_to_the_ones_found() {
    let dir = tempfile::tempdir().unwrap();
    let found_save = dir.path().join("EDIT00000000");
    std::fs::write(&found_save, b"x").unwrap();
    let gone = dir.path().join("gone");
    for detection_is_slow in [true, false] {
        let candidate = SaveCandidate {
            edit_file: found_save.clone(),
            family: SaveFamily::FootballLife26,
        };
        let detect = std::sync::Arc::new(move || {
            if detection_is_slow {
                std::thread::sleep(Duration::from_millis(300));
            }
            (vec![candidate.clone()], Some(fake_game_folder()))
        });
        let mut app = restarted(dir.path(), &gone, &gone, detect);
        wait_until(&mut app, "the places that were found", |app| {
            app.setup().save_path.as_deref() == Some(found_save.as_path())
                && app.setup().game_path == Some(fake_game_folder())
        });

        // A choice of the user stays, however wrong it is.
        app.dispatch(Action::SaveChosen(gone.clone()));
        wait_until(&mut app, "the check of the choice", |app| {
            matches!(app.setup().save, SaveStatus::Missing(_))
        });
        app.poll();
        assert_eq!(app.setup().save_path.as_deref(), Some(gone.as_path()));
    }
}

/// Detection that finds these saves, and the stand-in game folder.
fn finds(saves: &[&std::path::Path]) -> fl_app::gui::Detect {
    let saves: Vec<SaveCandidate> = saves
        .iter()
        .map(|path| SaveCandidate {
            edit_file: path.to_path_buf(),
            family: SaveFamily::FootballLife26,
        })
        .collect();
    std::sync::Arc::new(move || (saves.clone(), Some(fake_game_folder())))
}

#[test]
fn a_remembered_save_that_cannot_be_used_is_not_swapped_for_another() {
    let dir = tempfile::tempdir().unwrap();
    let (first, mine) = (dir.path().join("first"), dir.path().join("mine"));
    std::fs::write(&first, b"x").unwrap();
    std::fs::write(&mine, b"damaged").unwrap();
    let detect = finds(&[&first, &mine]);
    let mut app = restarted(dir.path(), &mine, &fake_game_folder(), detect);
    wait_until(&mut app, "detection and the check", |app| {
        !app.setup().detected.is_empty() && matches!(app.setup().save, SaveStatus::Invalid(_))
    });
    app.poll();
    assert_eq!(app.setup().save_path.as_deref(), Some(mine.as_path()));
}

#[test]
fn a_wrong_game_folder_does_not_change_the_save() {
    let Some(save) = reference_save() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let saves = dir.path().join("saves");
    std::fs::create_dir(&saves).unwrap();
    let (first, mine) = (saves.join("first"), saves.join("mine"));
    std::fs::copy(&save, &first).unwrap();
    std::fs::copy(&save, &mine).unwrap();
    let detect = finds(&[&first, &mine]);
    let mut app = restarted(dir.path(), &mine, &fake_game_folder(), detect);
    let is_ready = |app: &App| matches!(app.setup().save, SaveStatus::Ready { .. });
    wait_until(&mut app, "detection and the check", |app| {
        !app.setup().detected.is_empty() && is_ready(app)
    });

    // The folder of the saves is not the game's.
    app.dispatch(Action::GameChosen(saves.clone()));
    wait_until(&mut app, "the check of the folder", |app| {
        matches!(app.setup().save, SaveStatus::Invalid(_))
    });
    app.poll();
    assert_eq!(app.setup().save_path.as_deref(), Some(mine.as_path()));
    app.dispatch(Action::GameChosen(fake_game_folder()));
    wait_until(&mut app, "the check of the right folder", is_ready);
    assert_eq!(app.setup().save_path.as_deref(), Some(mine.as_path()));

    // Nor does a save that goes missing later on.
    std::fs::remove_file(&mine).unwrap();
    app.dispatch(Action::GameChosen(fake_game_folder()));
    wait_until(&mut app, "the check of the missing save", |app| {
        matches!(app.setup().save, SaveStatus::Missing(_))
    });
    app.poll();
    assert_eq!(app.setup().save_path.as_deref(), Some(mine.as_path()));
}

#[test]
fn a_click_on_a_save_that_was_found_beats_what_was_typed() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    std::fs::write(&first, b"x").unwrap();
    std::fs::write(&second, b"x").unwrap();
    let app = restarted(
        dir.path(),
        &first,
        &fake_game_folder(),
        finds(&[&first, &second]),
    );
    let mut harness = Harness::builder().build_ui_state(|ui, app: &mut App| app.show(ui), app);
    wait_until(harness.state_mut(), "detection", |app| {
        app.setup().detected.len() == 2
    });
    harness.run_steps(3);
    // The one in use, too: the click takes back what was typed.
    for (label, path) in [
        ("Football Life 2026 (2)", &second),
        ("Football Life 2026 (2)", &second),
        ("Football Life 2026", &first),
    ] {
        type_path(&mut harness, 0, "somewhere else ");
        harness.get_by_label(label).click();
        harness.run_steps(3);
        let setup = harness.state().setup();
        assert_eq!(setup.save_path.as_deref(), Some(path.as_path()));
        assert_eq!(setup.save_text, path.display().to_string());
    }
}
