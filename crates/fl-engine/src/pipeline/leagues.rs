//! Promotion and relegation: clubs that play in a different league this
//! season are moved to the matching division of the save.
//!
//! The save's league membership is a list of divisions (Premier League,
//! Championship, ...). FotMob knows today's leagues. Each division is matched
//! to its FotMob league through the current league of a few of its bound
//! clubs, then confirmed against that league's current team list. In a save
//! that is some seasons old most clubs of a lower division may have moved on;
//! its league is then the one most clubs of both divisions play in, those of
//! the league above left out.
//!
//! Only neighbouring divisions of one country are ever paired, and a club that
//! is now in the upper league but sits in the lower division swaps places with
//! one that is no longer in the upper league, so every division keeps its
//! size. Clubs the save does not have are never created: as many clubs as it
//! lacks stay where they no longer play. Divisions that no league matches
//! clearly are left as they were, which a warning says.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use fl_save::edit_file::EditFile;
use fl_sources::fotmob::{FotmobError, FotmobOptions, FotmobScraper};
use fl_sources::leagues::{LeagueTeams, TeamLeague, fetch_leagues_teams};

use super::Reporter;
use crate::api::{CancelToken, ErrorCode, Stage, UpdateError};
use crate::club_identity::ClubIdentityIndex;
use crate::report::LeagueMove;
use crate::services::Services;

/// Clubs asked about their league per division.
const SAMPLES_PER_DIVISION: usize = 5;
/// Fewest answers a division needs before its country or league is trusted.
const MIN_ANSWERS: usize = 3;
/// Share of the answers that must agree on a country.
const MIN_AGREEMENT: f64 = 0.6;
/// Leagues tried per division, most voted first.
const MAX_CANDIDATES: usize = 3;
/// Divisions outside this size are cups and mixed groups, not leagues.
const DIVISION_SIZES: std::ops::RangeInclusive<usize> = 8..=40;
/// Fewest clubs of a division that must be bound to FotMob.
const MIN_BOUND: usize = 8;

/// A division matched to a FotMob league.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedLeague {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) country: String,
    /// FotMob ids of the league's teams this season, the leaders first.
    pub(crate) teams: Vec<i64>,
}

impl ResolvedLeague {
    fn place(&self, club: Option<i64>) -> Option<usize> {
        self.teams.iter().position(|&team| Some(team) == club)
    }
}

/// One club moving up and one moving down between neighbouring divisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Swap {
    pub(crate) upper: usize,
    pub(crate) lower: usize,
    /// Save club that now plays in the upper league.
    pub(crate) up: u32,
    /// Save club that no longer does.
    pub(crate) down: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SwapPlan {
    pub(crate) swaps: Vec<Swap>,
    /// Which clubs stay in a league they left, as nobody takes their place.
    pub(crate) notes: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

/// What the league step did.
#[derive(Debug, Default)]
pub(crate) struct Moved {
    pub(crate) moves: Vec<LeagueMove>,
    pub(crate) warnings: Vec<String>,
}

/// `count` ids spread evenly over `ids` (all of them when there are few).
fn pick_samples(ids: &[i64], count: usize) -> Vec<i64> {
    if ids.len() <= count {
        return ids.to_vec();
    }
    (0..count)
        .map(|k| ids[k * (ids.len() - 1) / (count - 1)])
        .collect()
}

/// The country most of `answers` agree on, if enough of them answered.
fn agreed_country(answers: &[&TeamLeague]) -> Option<String> {
    if answers.len() < MIN_ANSWERS {
        return None;
    }
    let mut votes: HashMap<&str, usize> = HashMap::new();
    for answer in answers.iter().filter(|a| !a.country.is_empty()) {
        *votes.entry(&answer.country).or_default() += 1;
    }
    let (country, count) = votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))?;
    (count as f64 >= MIN_AGREEMENT * answers.len() as f64).then(|| country.to_owned())
}

/// League ids named by `answers`, most voted first (ties by id).
fn ranked_leagues(answers: &[&TeamLeague]) -> Vec<i64> {
    let mut votes: HashMap<i64, usize> = HashMap::new();
    for answer in answers {
        *votes.entry(answer.league_id).or_default() += 1;
    }
    let mut ranked: Vec<(i64, usize)> = votes.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.into_iter().map(|(id, _)| id).collect()
}

/// Whether most of the division's bound clubs play in `league` today.
fn confirms(bound: &[i64], league: &LeagueTeams) -> bool {
    let teams: HashSet<i64> = league.teams.iter().map(|(id, _)| *id).collect();
    let inside = bound.iter().filter(|id| teams.contains(id)).count();
    bound.len() >= MIN_BOUND && inside * 2 > bound.len()
}

/// The league of a division many of whose clubs have moved on, below that of
/// the division above: the one most of `answers` name, which are those of the
/// division's `clubs` and of the clubs that left the league above. At least a
/// third as many as the division has clubs must name it.
fn league_below(answers: &[&TeamLeague], above: &ResolvedLeague, clubs: usize) -> Option<i64> {
    let elsewhere: Vec<&TeamLeague> = answers
        .iter()
        .copied()
        .filter(|answer| answer.league_id != above.id && answer.country == above.country)
        .collect();
    let votes = |league: i64| elsewhere.iter().filter(|a| a.league_id == league).count();
    let ranked = ranked_leagues(&elsewhere);
    let first = *ranked.first()?;
    let second = ranked.get(1).map_or(0, |&league| votes(league));
    (votes(first) > second && votes(first) * 3 >= clubs).then_some(first)
}

/// Which divisions are worth asking about: leagues of a plausible size with
/// enough clubs bound to FotMob. Index → the bound FotMob ids, in slot order.
fn bound_clubs(
    divisions: &[Vec<u32>],
    fotmob_of: &dyn Fn(u32) -> Option<i64>,
) -> Vec<Option<Vec<i64>>> {
    divisions
        .iter()
        .map(|members| {
            let bound: Vec<i64> = members.iter().filter_map(|&id| fotmob_of(id)).collect();
            (DIVISION_SIZES.contains(&members.len()) && bound.len() >= MIN_BOUND).then_some(bound)
        })
        .collect()
}

/// Pair every division with its neighbour when both resolved to different
/// leagues of one country, and let clubs that came up trade places with clubs
/// that went down. `dropped` are FotMob's clubs that left the first league of
/// their country.
pub(crate) fn plan_swaps(
    divisions: &[Vec<u32>],
    resolved: &[Option<ResolvedLeague>],
    fotmob_of: &dyn Fn(u32) -> Option<i64>,
    dropped: &HashSet<i64>,
    name_of: &dyn Fn(u32) -> String,
) -> SwapPlan {
    let mut plan = SwapPlan::default();
    let mut divisions = divisions.to_vec();
    for upper in 0..divisions.len().saturating_sub(1) {
        let lower = upper + 1;
        let (Some(high), Some(low)) = (&resolved[upper], &resolved[lower]) else {
            continue;
        };
        if high.id == low.id || high.country.is_empty() || high.country != low.country {
            continue;
        }
        let in_high = |id: u32| high.place(fotmob_of(id));
        let in_low = |id: u32| low.place(fotmob_of(id));
        let has_dropped = |id: u32| fotmob_of(id).is_some_and(|club| dropped.contains(&club));
        let mut up = divisions[lower].clone();
        up.retain(|&id| in_high(id).is_some() && in_low(id).is_none());
        let mut down = divisions[upper].clone();
        down.retain(|&id| in_high(id).is_none() && (in_low(id).is_some() || has_dropped(id)));
        // The best of the upper league come up. Those that belong into the
        // lower one go down before others, its last ones first.
        let places = up.len().min(down.len());
        let (up, kept_low) = first_of(up, places, in_high);
        let (down, kept_high) = first_of(down, places, |id| {
            (in_low(id).is_none(), Reverse(in_low(id)))
        });
        let names = |ids: &[u32]| {
            let names: Vec<String> = ids.iter().map(|&id| name_of(id)).collect();
            names.join(", ")
        };
        if !kept_low.is_empty() {
            plan.warnings.push(format!(
                "Still in {} although they now play in {}, as no club was found to trade places \
                 with: {}",
                low.name,
                high.name,
                names(&kept_low)
            ));
        }
        if !kept_high.is_empty() {
            plan.notes.push(format!(
                "Still in {} although they no longer play there, as no club of the save \
                 came up in their place: {}",
                high.name,
                names(&kept_high)
            ));
        }
        let swaps: Vec<Swap> = up
            .into_iter()
            .zip(down)
            .map(|(up, down)| Swap {
                upper,
                lower,
                up,
                down,
            })
            .collect();
        divisions = apply_swaps(&divisions, &swaps);
        plan.swaps.extend(swaps);
    }
    plan
}

/// The first `count` of `clubs` by `rank`, and the others; both in the order
/// of `clubs`.
fn first_of<K: Ord>(
    clubs: Vec<u32>,
    count: usize,
    rank: impl Fn(u32) -> K,
) -> (Vec<u32>, Vec<u32>) {
    let mut ranked = clubs.clone();
    ranked.sort_by_key(|&id| rank(id));
    ranked.truncate(count);
    clubs.into_iter().partition(|id| ranked.contains(id))
}

/// `divisions` after every swap: the promoted club takes the relegated
/// club's slot and the other way round.
pub(crate) fn apply_swaps(divisions: &[Vec<u32>], swaps: &[Swap]) -> Vec<Vec<u32>> {
    let mut result = divisions.to_vec();
    for swap in swaps {
        let from_lower = result[swap.lower].iter().position(|&id| id == swap.up);
        let from_upper = result[swap.upper].iter().position(|&id| id == swap.down);
        if let (Some(low_at), Some(high_at)) = (from_lower, from_upper) {
            result[swap.lower][low_at] = swap.down;
            result[swap.upper][high_at] = swap.up;
        }
    }
    result
}

fn fetch_failure(error: FotmobError) -> UpdateError {
    match error {
        FotmobError::Cancelled => UpdateError {
            code: ErrorCode::Cancelled,
            stage: Some(Stage::Fetching),
            message: "Update cancelled".into(),
        },
        FotmobError::Incomplete(message) => UpdateError {
            code: ErrorCode::FetchFailed,
            stage: Some(Stage::Fetching),
            message,
        },
    }
}

/// Match divisions to leagues and move the clubs that changed league.
/// Network trouble and ambiguity are warnings, never a failed run; only
/// cancellation is an error. `known` holds the leagues of the clubs this run
/// already read; other clubs are read through `team_cache_dir`. With `dry_run`
/// the in-memory save is still changed (it is never written).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    edit: &mut EditFile,
    identity: &ClubIdentityIndex,
    known: &[TeamLeague],
    team_cache_dir: &Path,
    services: &Services,
    reporter: &mut Reporter<'_>,
    cancel: &CancelToken,
    dry_run: bool,
) -> Result<Moved, UpdateError> {
    let mut moved = Moved::default();
    let divisions: Vec<Vec<u32>> = edit.league_divisions().to_vec();
    let fotmob_of = |team: u32| identity.fotmob_for_pes(team);
    let bound = bound_clubs(&divisions, &fotmob_of);
    if bound.iter().all(Option::is_none) {
        moved.warnings.push(
            "League update skipped: no league division has enough clubs matched to FotMob".into(),
        );
        return Ok(moved);
    }

    let http = services.http_client(cancel, Stage::Fetching)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| UpdateError {
            code: ErrorCode::Internal,
            stage: Some(Stage::Fetching),
            message: format!("Could not start the async runtime: {error}"),
        })?;

    // Which league does each division play in? Ask a few clubs.
    reporter.say(
        Stage::Fetching,
        "Checking which league each division plays in",
    );
    let mut samples: Vec<Vec<i64>> = Vec::with_capacity(divisions.len());
    for clubs in &bound {
        samples.push(
            clubs
                .as_deref()
                .map_or_else(Vec::new, |ids| pick_samples(ids, SAMPLES_PER_DIVISION)),
        );
    }
    let mut sampled: Vec<i64> = samples.iter().flatten().copied().collect();
    sampled.sort_unstable();
    sampled.dedup();
    let mut answers: HashMap<i64, TeamLeague> = known
        .iter()
        .map(|answer| (answer.team_id, answer.clone()))
        .collect();
    let fotmob = FotmobScraper::new(
        http.clone(),
        FotmobOptions {
            cache_dir: Some(team_cache_dir.to_path_buf()),
            team_slugs: identity.slugs(),
            ..FotmobOptions::default()
        },
    );
    let ask = |clubs: &[i64], answers: &mut HashMap<i64, TeamLeague>| {
        let unknown = clubs.iter().filter(|id| !answers.contains_key(id));
        let unknown: Vec<i64> = unknown.copied().collect();
        if !unknown.is_empty() {
            let fetched = runtime
                .block_on(fotmob.fetch_team_leagues(&unknown, services.clock.now()))
                .map_err(fetch_failure)?;
            answers.extend(fetched.into_iter().map(|answer| (answer.team_id, answer)));
        }
        cancel.check(Stage::Fetching)
    };
    ask(&sampled, &mut answers)?;
    let answered = sampled.iter().filter(|id| answers.contains_key(id)).count();
    if answered * 2 < sampled.len() {
        moved.warnings.push(format!(
            "League update skipped: FotMob answered for only {answered} of {} clubs, not enough to tell the leagues apart",
            sampled.len()
        ));
        return Ok(moved);
    }

    struct Candidate {
        country: String,
        leagues: Vec<i64>,
    }
    let candidates: Vec<Option<Candidate>> = samples
        .iter()
        .map(|ids| {
            let found: Vec<&TeamLeague> = ids.iter().filter_map(|id| answers.get(id)).collect();
            let country = agreed_country(&found)?;
            let mut leagues = ranked_leagues(&found);
            leagues.truncate(MAX_CANDIDATES);
            Some(Candidate { country, leagues })
        })
        .collect();

    // Only divisions with a same-country neighbour can swap anyone.
    let paired: Vec<bool> = (0..divisions.len())
        .map(|i| {
            let same = |j: usize| match (&candidates[i], &candidates[j]) {
                (Some(a), Some(b)) => a.country == b.country,
                _ => false,
            };
            (i > 0 && same(i - 1)) || (i + 1 < divisions.len() && same(i + 1))
        })
        .collect();
    let mut wanted: Vec<i64> = candidates
        .iter()
        .zip(&paired)
        .filter(|(_, paired)| **paired)
        .flat_map(|(candidate, _)| candidate.iter().flat_map(|c| c.leagues.iter().copied()))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        reporter.say(
            Stage::Fetching,
            "No division has a neighbour in the same country",
        );
        return Ok(moved);
    }

    reporter.say(
        Stage::Fetching,
        format!("Fetching the current teams of {} leagues", wanted.len()),
    );
    // Leagues that are no plain table (or failed to load) are only worth a
    // word when a division needed them.
    let mut tables: HashMap<i64, Result<LeagueTeams, String>> = HashMap::new();
    let load = |leagues: &[i64], tables: &mut HashMap<_, _>| {
        let fetched = runtime.block_on(fetch_leagues_teams(&http, leagues));
        for (id, result) in leagues.iter().zip(fetched) {
            let table = match result {
                Err(FotmobError::Cancelled) => return Err(fetch_failure(FotmobError::Cancelled)),
                other => other.map_err(|error| error.to_string()),
            };
            tables.insert(*id, table);
        }
        cancel.check(Stage::Fetching)
    };
    load(&wanted, &mut tables)?;

    let name_of = |team: u32| {
        let name = identity.save_clubs().get(&team);
        name.map_or_else(|| format!("#{team}"), String::clone)
    };
    let label = |index: usize| -> String {
        let first = divisions[index].first();
        format!(
            "the division of {}",
            first.map_or_else(|| "?".to_owned(), |&id| name_of(id))
        )
    };
    let mut resolved: Vec<Option<ResolvedLeague>> = vec![None; divisions.len()];
    for index in 0..divisions.len() {
        if !paired[index] {
            continue;
        }
        let (Some(candidate), Some(clubs)) = (&candidates[index], &bound[index]) else {
            continue;
        };
        let mut leagues = candidate.leagues.clone();
        let mut league = leagues.iter().copied().find(|id| {
            let table = tables.get(id).and_then(|table| table.as_ref().ok());
            table.is_some_and(|table| table.country == candidate.country && confirms(clubs, table))
        });
        let above = index.checked_sub(1).and_then(|upper| {
            let above = resolved[upper].as_ref()?;
            (above.country == candidate.country).then_some((above, bound[upper].as_ref()?))
        });
        if let (None, Some((above, of_above))) = (league, above) {
            let left = of_above.iter().filter(|id| !above.teams.contains(id));
            let both: Vec<i64> = clubs.iter().chain(left).copied().collect();
            ask(&both, &mut answers)?;
            let found: Vec<&TeamLeague> = both.iter().filter_map(|id| answers.get(id)).collect();
            league = league_below(&found, above, clubs.len());
            if let Some(id) = league
                && !tables.contains_key(&id)
            {
                load(&[id], &mut tables)?;
            }
            leagues.extend(league);
        }
        let found = league
            .and_then(|id| tables.get(&id)?.as_ref().ok())
            .filter(|table| table.country == candidate.country);
        match found {
            Some(table) => {
                reporter.say(
                    Stage::Fetching,
                    format!(
                        "{} plays in {} ({})",
                        label(index),
                        table.name,
                        table.country
                    ),
                );
                resolved[index] = Some(ResolvedLeague {
                    id: table.league_id,
                    name: table.name.clone(),
                    country: table.country.clone(),
                    teams: table.teams.iter().map(|(id, _)| *id).collect(),
                });
            }
            None => {
                leagues.sort_unstable();
                leagues.dedup();
                let reasons: Vec<String> = leagues
                    .iter()
                    .filter_map(|id| tables.get(id)?.as_ref().err())
                    .cloned()
                    .collect();
                let detail = if reasons.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", reasons.join("; "))
                };
                moved.warnings.push(format!(
                    "League update skipped for {}: FotMob's current leagues do not clearly match it{detail}",
                    label(index)
                ));
            }
        }
    }

    // Whoever left a country's first league has dropped, however far. A club
    // found by its name alone may be the wrong one (its women's team, say).
    let certain = |id: &i64| {
        known.iter().any(|answer| answer.team_id == *id) || identity.learned().contains_key(id)
    };
    let mut dropped: HashSet<i64> = HashSet::new();
    for index in 0..divisions.len() {
        let (Some(first), Some(clubs)) = (&resolved[index], &bound[index]) else {
            continue;
        };
        let above = index.checked_sub(1).map(|above| &candidates[above]);
        if above.is_some_and(|c| c.as_ref().is_none_or(|c| c.country == first.country)) {
            continue;
        }
        let mut gone = clubs.clone();
        gone.retain(|id| !first.teams.contains(id) && certain(id));
        ask(&gone, &mut answers)?;
        gone.retain(|id| {
            let answer = answers.get(id);
            answer.is_some_and(|a| a.country == first.country && a.league_id != first.id)
        });
        dropped.extend(gone);
    }

    reporter.say(
        Stage::Applying,
        "Planning league promotions and relegations",
    );
    let plan = plan_swaps(&divisions, &resolved, &fotmob_of, &dropped, &name_of);
    moved.warnings.extend(plan.warnings);
    for note in plan.notes {
        reporter.say(Stage::Applying, note);
    }
    if plan.swaps.is_empty() {
        reporter.say(Stage::Applying, "No club changed league");
        return Ok(moved);
    }
    let updated = apply_swaps(&divisions, &plan.swaps);
    if let Err(error) = edit.set_league_divisions(&updated) {
        moved
            .warnings
            .push(format!("League update skipped: {error}"));
        return Ok(moved);
    }

    for swap in &plan.swaps {
        let (Some(high), Some(low)) = (&resolved[swap.upper], &resolved[swap.lower]) else {
            continue;
        };
        for (team, from, to) in [
            (swap.up, &low.name, &high.name),
            (swap.down, &high.name, &low.name),
        ] {
            reporter.say(
                Stage::Applying,
                format!("League move: {} from {from} to {to}", name_of(team)),
            );
            moved.moves.push(LeagueMove {
                club: name_of(team),
                from: from.clone(),
                to: to.clone(),
                dry_run,
            });
        }
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fl_save::layout;
    use fl_sources::http::{BoxFuture, Request, Response, Transport, TransportError};
    use fl_sources::model::ClubPage;
    use fl_sources::team_index::TeamEntry;
    use serde_json::{Value, json};

    use super::*;
    use crate::club_identity::IdentityCache;
    use crate::services::FixedClock;

    fn league(id: i64, name: &str, country: &str, teams: &[i64]) -> Option<ResolvedLeague> {
        Some(ResolvedLeague {
            id,
            name: name.into(),
            country: country.into(),
            teams: teams.to_vec(),
        })
    }

    fn plan(divisions: &[Vec<u32>], resolved: &[Option<ResolvedLeague>]) -> SwapPlan {
        plan_with(divisions, resolved, &[])
    }

    fn plan_with(
        divisions: &[Vec<u32>],
        resolved: &[Option<ResolvedLeague>],
        dropped: &[i64],
    ) -> SwapPlan {
        let dropped = dropped.iter().copied().collect();
        let name_of = |id: u32| format!("Club {id}");
        plan_swaps(divisions, resolved, &fotmob_of, &dropped, &name_of)
    }

    fn pairs(plan: &SwapPlan) -> Vec<(u32, u32)> {
        plan.swaps.iter().map(|s| (s.up, s.down)).collect()
    }

    /// Save club `n` is FotMob team `1000 + n`; 99 is not bound.
    fn fotmob_of(team: u32) -> Option<i64> {
        (team != 99).then_some(i64::from(team) + 1000)
    }

    fn fm(ids: &[i64]) -> Vec<i64> {
        ids.iter().map(|id| id + 1000).collect()
    }

    #[test]
    fn promoted_and_relegated_clubs_trade_slots_and_sizes_hold() {
        // Premier League 1..=4, Championship 5..=9. Club 3 dropped, 7 came up.
        let divisions = vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8, 9]];
        let resolved = vec![
            league(47, "Premier League", "ENG", &fm(&[1, 2, 4, 7])),
            league(48, "Championship", "ENG", &fm(&[3, 5, 6, 8, 9])),
        ];
        let plan = plan(&divisions, &resolved);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.swaps,
            vec![Swap {
                upper: 0,
                lower: 1,
                up: 7,
                down: 3
            }]
        );
        let updated = apply_swaps(&divisions, &plan.swaps);
        assert_eq!(updated, vec![vec![1, 2, 7, 4], vec![5, 6, 3, 8, 9]]);
        assert_eq!(
            updated.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![4, 5],
            "sizes are unchanged"
        );
    }

    #[test]
    fn several_swaps_pair_in_slot_order() {
        let divisions = vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[3, 4, 5, 6])),
            league(2, "Second", "ENG", &fm(&[1, 2, 7, 8])),
        ];
        let plan = plan(&divisions, &resolved);
        assert_eq!(pairs(&plan), [(5, 1), (6, 2)]);
        assert_eq!(
            apply_swaps(&divisions, &plan.swaps),
            vec![vec![5, 6, 3, 4], vec![1, 2, 7, 8]]
        );
    }

    #[test]
    fn clubs_that_the_save_lacks_leave_the_best_of_the_others_up() {
        // Three clubs dropped and only one of those that replaced them is in
        // the save: the last of the lower league trades places with it.
        let divisions = vec![vec![1, 2, 3, 4], vec![5, 6, 7]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 5, 70, 71])),
            league(2, "Second", "ENG", &fm(&[3, 6, 2, 4, 7])),
        ];
        let plan = plan(&divisions, &resolved);
        assert_eq!(pairs(&plan), [(5, 4)]);
        assert_eq!(plan.warnings, [""; 0]);
        assert_eq!(
            plan.notes,
            [
                "Still in Top although they no longer play there, as no club of the save \
                 came up in their place: Club 2, Club 3"
            ]
        );
    }

    #[test]
    fn a_club_that_fell_deeper_goes_down_after_those_of_the_lower_league() {
        let divisions = vec![vec![1, 2, 3], vec![5, 6, 7]];
        let high = |teams: &[i64]| league(1, "Top", "ENG", &fm(teams));
        let low = league(2, "Second", "ENG", &fm(&[3, 7]));
        let gone = fm(&[2]);
        let one = plan_with(&divisions, &[high(&[1, 5]), low.clone()], &gone);
        assert_eq!(pairs(&one), [(5, 3)]);
        let both = plan_with(&divisions, &[high(&[1, 5, 6]), low.clone()], &gone);
        assert_eq!(pairs(&both), [(5, 2), (6, 3)]);
        // Nobody knows where club 2 plays: one that came up has to wait.
        let unknown = plan(&divisions, &[high(&[1, 6, 5]), low]);
        assert_eq!(pairs(&unknown), [(6, 3)]);
        assert_eq!(
            unknown.warnings,
            [
                "Still in Second although they now play in Top, as no club was found to trade \
                 places with: Club 5"
            ]
        );
    }

    #[test]
    fn a_club_that_came_up_without_a_place_is_not_sent_further_down() {
        // Club 5 plays in the first league now but no club made room for it.
        let divisions = vec![vec![1, 2], vec![5, 6], vec![8, 9]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 2, 5])),
            league(2, "Second", "ENG", &fm(&[6, 8])),
            league(3, "Third", "ENG", &fm(&[9])),
        ];
        let plan = plan(&divisions, &resolved);
        assert_eq!(pairs(&plan), []);
        assert_eq!(plan.warnings.len(), 2, "{:?}", plan.warnings);
    }

    #[test]
    fn a_club_can_fall_through_two_divisions() {
        let divisions = vec![vec![1, 2], vec![5, 6], vec![8, 9]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 5])),
            league(2, "Second", "ENG", &fm(&[6, 8])),
            league(3, "Third", "ENG", &fm(&[2, 9])),
        ];
        let plan = plan_with(&divisions, &resolved, &fm(&[2]));
        assert_eq!(pairs(&plan), [(5, 2), (8, 2)]);
        assert_eq!(
            apply_swaps(&divisions, &plan.swaps),
            [[1, 5], [8, 6], [2, 9]]
        );
    }

    /// FotMob has the new season of one league and the last one of the other.
    #[test]
    fn a_club_in_both_leagues_stays() {
        let divisions = vec![vec![1, 2, 3], vec![5, 6, 7]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 3, 5])),
            league(2, "Second", "ENG", &fm(&[3, 5, 6, 7])),
        ];
        assert_eq!(pairs(&plan_with(&divisions, &resolved, &fm(&[2]))), []);
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 3, 5, 6])),
            league(2, "Second", "ENG", &fm(&[2, 3, 7])),
        ];
        let plan = plan(&divisions, &resolved);
        assert_eq!(pairs(&plan), [(5, 2)], "3 does not make room for 6");
    }

    #[test]
    fn unbound_clubs_are_never_moved() {
        // Club 99 has no FotMob id: it stays, so one promotion has no partner.
        let divisions = vec![vec![1, 99], vec![5, 6]];
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 5])),
            league(2, "Second", "ENG", &fm(&[6])),
        ];
        let plan = plan(&divisions, &resolved);
        assert!(plan.swaps.is_empty());
        assert_eq!(plan.warnings.len(), 1);
    }

    #[test]
    fn only_neighbouring_divisions_of_one_country_are_paired() {
        let divisions = vec![vec![1, 2], vec![5, 6], vec![9, 10]];
        // Club 5 plays in the top league now, but the neighbours are in
        // different countries; the unresolved third division is ignored.
        let resolved = vec![
            league(1, "Top", "ENG", &fm(&[1, 5])),
            league(2, "Other", "FRA", &fm(&[2, 6])),
            None,
        ];
        let plan = plan(&divisions, &resolved);
        assert_eq!(plan, SwapPlan::default());
    }

    #[test]
    fn samples_spread_over_the_division() {
        let ids: Vec<i64> = (0..20).collect();
        assert_eq!(pick_samples(&ids, 5), vec![0, 4, 9, 14, 19]);
        assert_eq!(pick_samples(&ids[..3], 5), vec![0, 1, 2]);
    }

    #[test]
    fn a_division_needs_a_clear_majority_for_country_and_league() {
        let answer = |team_id, league_id, country: &str| TeamLeague {
            team_id,
            league_id,
            country: country.into(),
        };
        let mixed = [
            answer(1, 47, "ENG"),
            answer(2, 47, "ENG"),
            answer(3, 48, "ENG"),
            answer(4, 87, "ESP"),
            answer(5, 87, "ESP"),
        ];
        let refs: Vec<&TeamLeague> = mixed.iter().collect();
        assert_eq!(
            agreed_country(&refs).as_deref(),
            Some("ENG"),
            "3 of 5 is exactly the bar"
        );
        assert_eq!(ranked_leagues(&refs), vec![47, 87, 48]);
        assert_eq!(agreed_country(&refs[..2]), None, "too few answers");
        let split = [
            answer(1, 47, "ENG"),
            answer(2, 47, "ENG"),
            answer(4, 87, "ESP"),
            answer(5, 87, "ESP"),
            answer(6, 53, "FRA"),
        ];
        let refs: Vec<&TeamLeague> = split.iter().collect();
        assert_eq!(agreed_country(&refs), None);
    }

    #[test]
    fn a_league_must_contain_most_of_the_divisions_bound_clubs() {
        let table = |ids: &[i64]| LeagueTeams {
            league_id: 1,
            name: "L".into(),
            country: "ENG".into(),
            season: "2026/2027".into(),
            teams: ids.iter().map(|&id| (id, String::new())).collect(),
        };
        let bound: Vec<i64> = (1..=10).collect();
        assert!(confirms(&bound, &table(&[1, 2, 3, 4, 5, 6, 77])));
        assert!(!confirms(&bound, &table(&[1, 2, 3, 4, 5, 77, 78])));
        assert!(
            !confirms(&bound[..5], &table(&[1, 2, 3, 4, 5])),
            "too few bound clubs"
        );
    }

    #[test]
    fn an_old_division_is_told_by_the_league_below_the_one_above() {
        let above = league(47, "Premier League", "ENG", &[]).unwrap();
        // How many clubs play in which league: those of a division of twelve
        // and those that left the league above.
        let of = |leagues: &[(usize, i64, &str)]| {
            let answers: Vec<TeamLeague> = leagues
                .iter()
                .flat_map(|&(count, league_id, country)| {
                    std::iter::repeat_n((league_id, country), count)
                })
                .enumerate()
                .map(|(team, (league_id, country))| TeamLeague {
                    team_id: team as i64,
                    league_id,
                    country: country.into(),
                })
                .collect();
            league_below(&answers.iter().collect::<Vec<_>>(), &above, 12)
        };
        assert_eq!(
            of(&[(6, 47, "ENG"), (5, 48, "ENG"), (4, 108, "ENG")]),
            Some(48)
        );
        assert_eq!(of(&[(4, 48, "ENG"), (4, 108, "ENG")]), None, "a tie");
        assert_eq!(of(&[(9, 47, "ENG"), (3, 48, "ENG")]), None, "too few");
        assert_eq!(of(&[(4, 48, "ENG"), (5, 9, "WAL")]), Some(48));
        assert_eq!(of(&[(12, 47, "ENG")]), None);
    }

    /// What FotMob's pages say.
    #[derive(Clone, Default)]
    struct Web {
        /// The clubs in the table of each league.
        tables: HashMap<i64, Vec<i64>>,
        /// The league that each club's own page names.
        league_of: HashMap<i64, i64>,
    }

    impl Web {
        fn page(&self, url: &str) -> Option<String> {
            let path = url.strip_prefix("https://www.fotmob.com/")?;
            let (kind, rest) = path.split_once('/')?;
            let id: i64 = rest.split('/').next()?.parse().ok()?;
            let props: Value = if kind == "leagues" {
                let teams = self.tables.get(&id)?.iter();
                let rows: Vec<Value> = teams.map(|id| json!({"id": id, "name": "x"})).collect();
                json!({
                    "details": {"id": id, "name": format!("League {id}"), "country": "ENG",
                                "selectedSeason": "2026", "latestSeason": "2026"},
                    "table": [{"data": {"table": {"all": rows}}}],
                })
            } else {
                let details = json!({
                    "id": id, "name": "x", "country": "ENG", "primaryLeagueId": self.league_of[&id],
                });
                json!({"fallback": {format!("team-{id}"): {"details": details}}})
            };
            let data = json!({"props": {"pageProps": props}});
            Some(format!(
                r#"<script id="__NEXT_DATA__" type="application/json">{data}</script>"#
            ))
        }
    }

    impl Transport for Web {
        fn execute<'a>(
            &'a self,
            request: &'a Request,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            let page = self.page(&request.url);
            Box::pin(async move {
                Ok(Response {
                    status: if page.is_some() { 200 } else { 404 },
                    headers: Default::default(),
                    body: page.unwrap_or_default().into(),
                })
            })
        }
    }

    /// A save, and what the update knows about its clubs.
    #[derive(Default)]
    struct World {
        web: Web,
        divisions: Vec<std::ops::RangeInclusive<u32>>,
        /// Clubs whose page was not read: known by their name alone.
        unread: Vec<u32>,
        /// Clubs that an earlier update knew by their squad.
        learned: Vec<u32>,
    }

    impl World {
        /// The clubs in each league's table; the pages of all others name
        /// `other` as their league.
        fn new(
            divisions: Vec<std::ops::RangeInclusive<u32>>,
            tables: &[(i64, &[i64])],
            other: i64,
        ) -> Self {
            let clubs = divisions.iter().cloned().flatten();
            let mut web = Web::default();
            web.league_of
                .extend(clubs.map(|id| (i64::from(id) + 1000, other)));
            for &(league, clubs) in tables {
                let clubs = fm(clubs);
                web.league_of.extend(clubs.iter().map(|&id| (id, league)));
                web.tables.insert(league, clubs);
            }
            Self {
                web,
                divisions,
                ..Self::default()
            }
        }

        /// Clubs 1 to 10 are in the first division, 11 to 20 in the second.
        /// Since then 7 to 9 have dropped to the second league, 10 and 18 to
        /// 20 to the third, and 11 to 14 have come up: few of the second
        /// division are still where they were.
        fn some_seasons_ago() -> Self {
            let first = [1, 2, 3, 4, 5, 6, 11, 12, 13, 14];
            let second = [15, 16, 17, 7, 8, 9, 81, 82, 83, 84];
            Self::new(vec![1..=10, 11..=20], &[(1, &first), (2, &second)], 3)
        }

        /// The divisions one after another, each from a round slot on.
        fn save(&self) -> EditFile {
            let clubs: Vec<u32> = self.divisions.iter().cloned().flatten().collect();
            let mut save = vec![0; layout::EXPECTED_DATA_SIZE];
            save[layout::HDR_TEAM_COUNT] = clubs.len() as u8;
            for (slot, id) in clubs.iter().enumerate() {
                let entry = layout::TEAM_START + slot * layout::TEAM_ENTRY_SIZE;
                save[entry..entry + 4].copy_from_slice(&id.to_le_bytes());
            }
            for (index, division) in self.divisions.iter().enumerate() {
                for (slot, id) in division.clone().enumerate() {
                    let at = layout::COMPETITION_ENTRY_START + (index * 32 + slot) * 4;
                    save[at..at + 4].copy_from_slice(&id.to_le_bytes());
                }
            }
            EditFile::from_bytes(save).unwrap()
        }

        /// The divisions after the step, and what it did.
        fn after(&self) -> (Vec<Vec<u32>>, Moved) {
            let clubs: Vec<u32> = self.divisions.iter().cloned().flatten().collect();
            let known: Vec<TeamLeague> = clubs
                .iter()
                .filter(|id| !self.unread.contains(id))
                .map(|&id| TeamLeague {
                    team_id: i64::from(id) + 1000,
                    league_id: self.web.league_of[&(i64::from(id) + 1000)],
                    country: "ENG".into(),
                })
                .collect();
            // No name is like another one.
            let name = |id: u32| {
                let letter = |at: u32| char::from(b'a' + u8::try_from(at).unwrap());
                String::from_iter([letter(id / 26), letter(id % 26)]).repeat(4)
            };
            let names = clubs.iter().map(|&id| (id, name(id))).collect();
            let entry = |&id: &u32| TeamEntry {
                fotmob_id: i64::from(id) + 1000,
                name: name(id),
                slug: name(id),
                url: String::new(),
            };
            let catalog: Vec<TeamEntry> = clubs.iter().map(entry).collect();
            let state = tempfile::tempdir().unwrap();
            let cache = IdentityCache::new(state.path().join("identity.json"), "save".into());
            let mut identity = ClubIdentityIndex::build(&names, &catalog, cache);
            for &club in &self.learned {
                let page = ClubPage {
                    team_id_fotmob: i64::from(club) + 1000,
                    ..ClubPage::default()
                };
                identity.adopt(&page, club, Some(90.0));
            }
            let services = Services {
                clock: Arc::new(FixedClock("2026-10-24T12:00:00Z".parse().unwrap())),
                transport: Some(Arc::new(self.web.clone())),
                skip_sleeps: true,
                ..Services::live()
            };
            let mut edit = self.save();
            let moved = run(
                &mut edit,
                &identity,
                &known,
                state.path(),
                &services,
                &mut Reporter::new(&mut |_| ()),
                &CancelToken::new(),
                false,
            );
            (edit.league_divisions().to_vec(), moved.unwrap())
        }
    }

    #[test]
    fn a_save_of_some_seasons_ago_gets_the_leagues_of_today() {
        let (divisions, moved) = World::some_seasons_ago().after();
        assert_eq!(moved.warnings, [""; 0]);
        assert_eq!(
            divisions,
            [
                [1, 2, 3, 4, 5, 6, 11, 12, 13, 14],
                [7, 8, 9, 10, 15, 16, 17, 18, 19, 20]
            ]
        );
        assert_eq!(moved.moves.len(), 8);
        assert_eq!(moved.moves[1].from, "League 1");
        assert_eq!(moved.moves[1].to, "League 2");
    }

    /// Its name may have led to another club, which never was in the league.
    #[test]
    fn a_club_makes_room_when_it_certainly_left_the_league() {
        let stays = |world: &World| {
            let (divisions, moved) = world.after();
            let stays = divisions[0].contains(&10);
            assert_eq!(moved.moves.len(), if stays { 6 } else { 8 });
            assert_eq!(moved.warnings.len(), usize::from(stays));
            stays
        };
        let mut world = World::some_seasons_ago();
        world.unread = vec![10];
        assert!(stays(&world), "known by its name alone");
        world.learned = vec![10];
        assert!(!stays(&world));
        // The table may lack it for now.
        world.web.league_of.insert(1010, 1);
        assert!(stays(&world), "its page names the league");
    }

    #[test]
    fn whoever_came_up_to_a_league_that_cannot_be_read_does_not_go_down() {
        // 11 plays in the first league, whose page is missing. 21 and 22 came
        // up from the third, but only 12 went there.
        let second = [13, 14, 15, 16, 17, 18, 19, 20, 21, 22];
        let third = [12, 23, 24, 25, 26, 27, 28, 29, 30, 81];
        let tables: [(i64, &[i64]); 2] = [(2, &second), (3, &third)];
        let world = World::new(vec![1..=10, 11..=20, 21..=30], &tables, 1);
        let (divisions, moved) = world.after();
        assert_eq!(divisions[1], [11, 21, 13, 14, 15, 16, 17, 18, 19, 20]);
        assert_eq!(divisions[2], [12, 22, 23, 24, 25, 26, 27, 28, 29, 30]);
        assert_eq!(moved.moves.len(), 2);
        assert_eq!(moved.warnings.len(), 2, "{:?}", moved.warnings);
    }
}
