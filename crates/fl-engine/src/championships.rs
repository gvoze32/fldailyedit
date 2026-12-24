//! The championship (league division) list of one save, resolved to league
//! names through FotMob. Used by the setup screen before a run so the user can
//! pick which championships to update.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use fl_save::crypto::MasterKey;
use fl_save::edit_file::EditFile;
use fl_save::native::{NativeLocations, TeamBinDatabase, load_database};
use fl_sources::leagues::fetch_team_leagues;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{CancelToken, Championship, Environment, ErrorCode, Progress, Stage, UpdateError};
use crate::club_identity::{ClubIdentityIndex, IdentityCache};
use crate::match_db::save_club_names;
use crate::paths::StatePaths;
use crate::pipeline::Reporter;
use crate::pipeline::prepare::resolve_path;
use crate::services::Services;
use crate::team_catalog;

const CACHE_VERSION: i64 = 1;

#[derive(Serialize, Deserialize)]
struct CachedChampionships {
    version: i64,
    fingerprint: String,
    championships: Vec<Championship>,
}

fn error(code: ErrorCode, message: impl Into<String>) -> UpdateError {
    UpdateError {
        code,
        stage: Some(Stage::Validating),
        message: message.into(),
    }
}

fn fingerprint(divisions: &[Vec<u32>]) -> String {
    let mut hasher = Sha256::new();
    for division in divisions {
        for team_id in division {
            hasher.update(team_id.to_le_bytes());
        }
        hasher.update([0u8]);
    }
    format!("{:x}", hasher.finalize())
}

fn fallback_name(index: usize, first_club: Option<&str>) -> String {
    match first_club {
        Some(club) if !club.is_empty() => format!("Division {} ({club})", index + 1),
        _ => format!("Division {}", index + 1),
    }
}

fn fallback_divisions(
    divisions: &[Vec<u32>],
    club_names: &BTreeMap<u32, String>,
) -> Vec<Championship> {
    divisions
        .iter()
        .enumerate()
        .map(|(index, division)| Championship {
            index,
            name: fallback_name(
                index,
                division
                    .first()
                    .and_then(|id| club_names.get(id))
                    .map(String::as_str),
            ),
            country: String::new(),
            clubs: division.len(),
        })
        .collect()
}

/// List the championships of `save_path`, resolving names through FotMob with
/// the shared live services. Failures to reach FotMob fall back to numbered
/// divisions with their first club, so the list is always usable offline.
pub fn list(
    save_path: &Path,
    game_root: Option<&Path>,
    env: &Environment,
) -> Result<Vec<Championship>, UpdateError> {
    list_with(save_path, game_root, env, &Services::live())
}

/// [`list`] with injected services (tests).
pub fn list_with(
    save_path: &Path,
    game_root: Option<&Path>,
    env: &Environment,
    services: &Services,
) -> Result<Vec<Championship>, UpdateError> {
    let raw = std::fs::read(save_path).map_err(|failure| {
        error(
            ErrorCode::InvalidSave,
            format!("Could not read {}: {failure}", save_path.display()),
        )
    })?;
    let blocks = fl_save::crypto::decrypt(&raw).map_err(|failure| {
        error(
            ErrorCode::InvalidSave,
            format!("Could not decrypt {}: {failure}", save_path.display()),
        )
    })?;
    let header = blocks.save_header();
    let pes21 = blocks.key != MasterKey::FootballLife2027 && header.is_pes21();
    let edit = EditFile::from_bytes(blocks.data).map_err(|failure| {
        error(
            ErrorCode::InvalidSave,
            format!("Could not read the decrypted save: {failure}"),
        )
    })?;
    let divisions = edit.league_divisions().to_vec();
    if divisions.is_empty() {
        return Ok(Vec::new());
    }

    let team_bin = if pes21 {
        None
    } else {
        load_database::<TeamBinDatabase>(&NativeLocations {
            game_root: game_root.map(Path::to_path_buf),
            ..NativeLocations::default()
        })
        .loaded
        .map(|loaded| loaded.database)
    };
    let club_names = save_club_names(&edit, team_bin.as_ref());

    let paths = StatePaths::new(&env.state_dir);
    let scope = resolve_path(save_path).to_string_lossy().into_owned();
    let cache_path = paths.championships_cache(&scope);
    let fingerprint = fingerprint(&divisions);
    if let Ok(text) = std::fs::read_to_string(&cache_path)
        && let Ok(cached) = serde_json::from_str::<CachedChampionships>(&text)
        && cached.version == CACHE_VERSION
        && cached.fingerprint == fingerprint
        && cached.championships.len() == divisions.len()
    {
        return Ok(cached.championships);
    }

    let cancel = CancelToken::new();
    let mut ignore = |_: Progress| {};
    let mut reporter = Reporter::new(&mut ignore);
    let catalog = match team_catalog::load(&paths, false, services, &mut reporter, &cancel) {
        Ok(catalog) => catalog,
        Err(failure) => {
            tracing::warn!("Championship names unavailable: {}", failure.message);
            return Ok(fallback_divisions(&divisions, &club_names));
        }
    };
    let identity = ClubIdentityIndex::build(
        &club_names,
        &catalog.teams,
        IdentityCache::new(paths.club_identity_cache(), scope),
    );

    let mut samples: Vec<Option<i64>> = vec![None; divisions.len()];
    let mut to_ask: Vec<i64> = Vec::new();
    for (index, division) in divisions.iter().enumerate() {
        if let Some(team_id) = division
            .iter()
            .find_map(|team_id| identity.fotmob_for_pes(*team_id))
        {
            samples[index] = Some(team_id);
            to_ask.push(team_id);
        }
    }
    to_ask.sort_unstable();
    to_ask.dedup();
    if to_ask.is_empty() {
        return Ok(fallback_divisions(&divisions, &club_names));
    }

    let http = match services.http_client(&cancel, Stage::Fetching) {
        Ok(http) => http,
        Err(failure) => {
            tracing::warn!("Championship names unavailable: {}", failure.message);
            return Ok(fallback_divisions(&divisions, &club_names));
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(failure) => {
            tracing::warn!("Championship names unavailable: {failure}");
            return Ok(fallback_divisions(&divisions, &club_names));
        }
    };
    let answers: HashMap<i64, _> = match runtime.block_on(fetch_team_leagues(&http, &to_ask)) {
        Ok(answers) => answers
            .into_iter()
            .map(|answer| (answer.team_id, answer))
            .collect(),
        Err(failure) => {
            tracing::warn!("Championship names unavailable: {failure}");
            return Ok(fallback_divisions(&divisions, &club_names));
        }
    };

    let mut resolved_count = 0usize;
    let championships: Vec<Championship> = divisions
        .iter()
        .enumerate()
        .map(|(index, division)| {
            let answer = samples[index].and_then(|team_id| answers.get(&team_id));
            let (name, country) = match answer {
                Some(answer) if !answer.league_name.is_empty() => {
                    resolved_count += 1;
                    (answer.league_name.clone(), answer.country.clone())
                }
                Some(answer) => (
                    format!("League {}", answer.league_id),
                    answer.country.clone(),
                ),
                None => (
                    fallback_name(
                        index,
                        division
                            .first()
                            .and_then(|id| club_names.get(id))
                            .map(String::as_str),
                    ),
                    String::new(),
                ),
            };
            Championship {
                index,
                name,
                country,
                clubs: division.len(),
            }
        })
        .collect();

    if resolved_count > 0 {
        let cached = CachedChampionships {
            version: CACHE_VERSION,
            fingerprint,
            championships: championships.clone(),
        };
        if let Ok(json) = serde_json::to_vec_pretty(&cached)
            && let Err(failure) = fl_fs::write_atomic(&cache_path, &json)
        {
            tracing::warn!("Could not store championship list cache: {failure}");
        }
    }
    Ok(championships)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_names_use_number_and_first_club() {
        let clubs = BTreeMap::from([(1, "Arsenal FC".to_owned())]);
        let divisions = vec![vec![1, 2], vec![3]];
        let names: Vec<String> = fallback_divisions(&divisions, &clubs)
            .into_iter()
            .map(|championship| championship.name)
            .collect();
        assert_eq!(names, ["Division 1 (Arsenal FC)", "Division 2"]);
    }

    #[test]
    fn fingerprint_changes_with_division_membership() {
        assert_eq!(fingerprint(&[vec![1, 2]]), fingerprint(&[vec![1, 2]]));
        assert_ne!(fingerprint(&[vec![1, 2]]), fingerprint(&[vec![2, 1]]));
        assert_ne!(
            fingerprint(&[vec![1, 2]]),
            fingerprint(&[vec![1, 2], vec![3]])
        );
    }
}
