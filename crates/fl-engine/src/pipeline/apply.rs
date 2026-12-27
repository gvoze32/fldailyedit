//! Stage 4: apply the plan to the in-memory save.
//!
//! Order: formations → tactics → roster actions (shirt numbers per team in
//! one batch) → game-plan repair (XI and bench by native rating) → captains.
//! Nothing touches disk here.

use std::collections::{BTreeMap, HashMap, HashSet};

use fl_save::edit_file::EditFile;
use fl_save::layout::{MIN_CLUB_ROSTER_SIZE, TacticalField};
use fl_save::roster::{AddRequest, MoveRequest, RepairOptions, RosterErrorKind};
use fl_sources::model::ScrapeResult;

use super::Reporter;
use super::prepare::fail;
use super::records::{captain_entry, made_room_entry, roster_map, transfer_entry};
use crate::api::{CancelToken, ChangeCounts, ErrorCode, Progress, Stage, UpdateError, UpdateParts};
use crate::log::LogRecord;
use crate::native::NativeData;
use crate::planning::{
    Plan, PlayerMatcher, RosterAction, ShirtStatus, SkippedTransfer, plan_captain_updates,
    plan_lineup_clubs, plan_shirt_batch,
};

/// Refusals that skip one event instead of failing the run: the save state
/// simply no longer matches the plan.
fn is_safe_refusal(kind: RosterErrorKind) -> bool {
    use RosterErrorKind as K;
    matches!(
        kind,
        K::SameTeam
            | K::SourceTeamMissing
            | K::DestinationTeamMissing
            | K::SourcePlayerMissing
            | K::DestinationPlayerExists
            | K::DuplicateClubRegistration
            | K::OverflowNotAuthorized
            | K::OverflowCandidateStale
            | K::NoSafeOverflowCandidate
            | K::LastGoalkeeper
    )
}

/// Everything the apply stage reads besides the save.
pub(crate) struct ApplyInput<'a> {
    pub plan: &'a Plan,
    pub scrape: &'a ScrapeResult,
    pub matcher: &'a dyn PlayerMatcher,
    pub native: &'a NativeData,
    pub club_ids: &'a HashSet<u32>,
    pub threshold: f64,
    pub allow_overflow_release: bool,
    pub dry_run: bool,
    /// Parts of the save this run may change.
    pub parts: UpdateParts,
}

/// What applying the plan changed.
#[derive(Debug, Default)]
pub(crate) struct Applied {
    pub(crate) counts: ChangeCounts,
    /// Applied-change records, transfers first, then captains.
    pub(crate) entries: Vec<LogRecord>,
    /// Clubs that got another formation, and which.
    pub(crate) formations: BTreeMap<u32, String>,
    /// Events the save refused at apply time.
    pub(crate) refused: Vec<SkippedTransfer>,
    pub(crate) gameplan_changed: bool,
    pub(crate) warnings: Vec<String>,
}

impl Applied {
    /// Fold the next round of a run into the totals. Changes add up; what the
    /// round found already current or refused describes the save as it stands,
    /// so the latest round replaces it.
    pub(crate) fn absorb(&mut self, round: Applied) {
        let (total, latest) = (&mut self.counts, round.counts);
        total.transfers += latest.transfers;
        total.shirt_numbers += latest.shirt_numbers;
        total.captains += latest.captains;
        total.tactics += latest.tactics;
        total.formations += latest.formations;
        total.unchanged = latest.unchanged;
        total.safety_skipped = latest.safety_skipped;
        self.entries.extend(round.entries);
        self.formations.extend(round.formations);
        self.refused = round.refused;
        self.gameplan_changed |= round.gameplan_changed;
    }

    /// Whether the save bytes differ from the input.
    pub(crate) fn is_effective(&self) -> bool {
        let counts = &self.counts;
        counts.transfers > 0
            || counts.shirt_numbers > 0
            || counts.captains > 0
            || counts.tactics > 0
            || counts.formations > 0
            || counts.league_moves > 0
            || self.gameplan_changed
    }
}

fn apply_failed(matched_name: &str, action_type: &str, detail: &str) -> UpdateError {
    let reason = if detail.is_empty() {
        String::new()
    } else {
        format!(" Reason: {detail}")
    };
    fail(
        ErrorCode::ApplyFailed,
        Stage::Applying,
        format!(
            "Failed: {matched_name} ({action_type}); entire batch rolled back.{reason} No changes were published."
        ),
    )
}

fn display_name(matched: &crate::planning::MatchedTransfer) -> &str {
    if matched.matched_player_name.is_empty() {
        &matched.transfer.player_name
    } else {
        &matched.matched_player_name
    }
}

/// Apply `input.plan` to `edit`. On `Err` the caller restores its snapshot.
pub(crate) fn apply(
    edit: &mut EditFile,
    input: &ApplyInput<'_>,
    cancel: &CancelToken,
    reporter: &mut Reporter<'_>,
) -> Result<Applied, UpdateError> {
    let stage = Stage::Applying;
    let plan = input.plan;
    let mut applied = Applied::default();
    let counts = &mut applied.counts;

    let mut changed_teams: HashSet<u32> = HashSet::new();
    let formations: &[(u32, String)] = if input.parts.formations {
        &plan.formations
    } else {
        &[]
    };
    for (team_id, formation) in formations {
        cancel.check(stage)?;
        match edit.set_team_formation(*team_id, formation) {
            Ok(changed) if changed > 0 => {
                counts.formations += 1;
                changed_teams.insert(*team_id);
                applied.formations.insert(*team_id, formation.clone());
            }
            Ok(_) => {}
            Err(error) => applied.warnings.push(format!(
                "Formation {formation} not applied to team {team_id}: {error}"
            )),
        }
    }
    if counts.formations > 0 {
        reporter.say(
            stage,
            format!("Game-plan formations changed: {} clubs", counts.formations),
        );
    }

    let tactics: &[(u32, Vec<(String, i32)>)] = if input.parts.tactics {
        &plan.tactics
    } else {
        &[]
    };
    for (team_id, settings) in tactics {
        cancel.check(stage)?;
        let fields: Option<Vec<(TacticalField, u8)>> = settings
            .iter()
            .map(|(name, value)| {
                Some((TacticalField::from_name(name)?, u8::try_from(*value).ok()?))
            })
            .collect();
        let Some(fields) = fields else {
            applied.warnings.push(format!(
                "Tactical profile for team {team_id} has an unknown setting"
            ));
            continue;
        };
        match edit.set_team_tactical_settings(*team_id, &fields) {
            Ok(changed) => counts.tactics += u32::try_from(changed).unwrap_or(u32::MAX),
            Err(error) => applied.warnings.push(format!(
                "Tactical settings not applied to team {team_id}: {error}"
            )),
        }
    }
    if counts.tactics > 0 {
        reporter.say(
            stage,
            format!("Tactical settings changed: {}", counts.tactics),
        );
    }

    let mut touched: HashSet<u32> = HashSet::new();
    let mut shirt_batches: HashMap<u32, HashMap<usize, ShirtStatus>> = HashMap::new();
    let total = plan.roster_actions.len();

    for (index, planned) in plan.roster_actions.iter().enumerate() {
        cancel.check(stage)?;
        if index % 25 == 0 && total > 0 {
            reporter.emit(Progress {
                stage,
                message: "Applying changes".to_owned(),
                current: u32::try_from(index).unwrap_or(u32::MAX),
                total: u32::try_from(total).unwrap_or(u32::MAX),
            });
        }
        let matched = &planned.matched;
        let transfer = &matched.transfer;
        if planned.action == RosterAction::Skip {
            counts.safety_skipped += 1;
            continue;
        }
        let Some(player_id) = matched.player_id else {
            continue;
        };
        let to_team = matched.to.team();
        if planned.action == RosterAction::Noop {
            counts.unchanged += 1;
            continue;
        }
        // The plan counts on everybody who joins before, but the save may have
        // refused one of them.
        if matches!(planned.action, RosterAction::Move | RosterAction::Release)
            && let Some(club) = planned.current_team_id.or(matched.from.team())
            && let Some(roster) = edit.roster(club)
            && roster.roster().count() <= MIN_CLUB_ROSTER_SIZE
        {
            counts.safety_skipped += 1;
            applied.refused.push(SkippedTransfer::from_match(
                matched,
                "roster_minimum",
                &format!(
                    "{} would drop below {MIN_CLUB_ROSTER_SIZE} players",
                    input.matcher.team_name(club)
                ),
                &[],
                Some(input.club_ids),
            ));
            continue;
        }
        let native_metadata = input.native.transfer_metadata(player_id);
        let preferred_shirt = input
            .parts
            .shirt_numbers
            .then_some(transfer.shirt_number)
            .flatten();
        let mut previous_shirt = None;

        // Whom a full club let go of for this signing, if the save took it.
        let outcome: Result<Option<u32>, (RosterErrorKind, String)> = match planned.action {
            RosterAction::ShirtUpdate => {
                let Some(target) = preferred_shirt else {
                    counts.unchanged += 1;
                    continue;
                };
                if let Some(team) = to_team
                    && !shirt_batches.contains_key(&team)
                {
                    let statuses = shirt_batch_for(edit, plan, team);
                    let updates: Vec<(u32, u32)> = statuses
                        .iter()
                        .filter_map(|(&action_index, status)| {
                            let item = &plan.roster_actions[action_index].matched;
                            let (player, number) = (item.player_id?, item.transfer.shirt_number?);
                            (status.is_clear() && status.previous != Some(number))
                                .then_some((player, number))
                        })
                        .collect();
                    if let Err(error) = sorted_batch_update(edit, team, updates) {
                        return Err(apply_failed(
                            display_name(matched),
                            matched.action_type(),
                            error.detail(),
                        ));
                    }
                    shirt_batches.insert(team, statuses);
                }
                let status = to_team
                    .and_then(|team| shirt_batches.get(&team))
                    .and_then(|batch| batch.get(&index));
                previous_shirt = match status {
                    Some(status) => status.previous,
                    None => to_team
                        .and_then(|team| edit.player_shirt_number(team, player_id))
                        .map(u32::from),
                };
                if previous_shirt == Some(target) {
                    counts.unchanged += 1;
                    continue;
                }
                if let Some(status) = status.filter(|status| !status.is_clear()) {
                    counts.safety_skipped += 1;
                    let detail = shirt_refusal(status, target, input.matcher);
                    applied.refused.push(SkippedTransfer::from_match(
                        matched,
                        "shirt_number_taken",
                        &detail,
                        &[],
                        Some(input.club_ids),
                    ));
                    continue;
                }
                Ok(None)
            }
            RosterAction::Move => {
                let (Some(from), Some(to)) = (planned.current_team_id, to_team) else {
                    return Err(apply_failed(
                        display_name(matched),
                        matched.action_type(),
                        "missing team",
                    ));
                };
                let mut request = MoveRequest::new(player_id, from, to);
                request.preferred_shirt_number = preferred_shirt;
                request.position = &transfer.position;
                request.allow_overflow_release = input.allow_overflow_release;
                request.planned_overflow_player_id = planned.overflow_player_id;
                edit.move_player(&request)
                    .map(|placement| placement.released)
                    .map_err(|e| (e.kind(), e.detail().to_owned()))
            }
            RosterAction::Add => {
                let Some(to) = to_team else {
                    return Err(apply_failed(
                        display_name(matched),
                        matched.action_type(),
                        "missing team",
                    ));
                };
                let mut request = AddRequest::new(player_id, to);
                request.preferred_shirt_number = preferred_shirt;
                request.position = &transfer.position;
                request.allow_overflow_release = input.allow_overflow_release;
                request.planned_overflow_player_id = planned.overflow_player_id;
                edit.add_player(&request)
                    .map(|placement| placement.released)
                    .map_err(|e| (e.kind(), e.detail().to_owned()))
            }
            RosterAction::Release => {
                let Some(from) = matched.from.team() else {
                    return Err(apply_failed(
                        display_name(matched),
                        matched.action_type(),
                        "missing team",
                    ));
                };
                edit.release_player(player_id, from)
                    .map(|()| None)
                    .map_err(|e| (e.kind(), e.detail().to_owned()))
            }
            RosterAction::Skip | RosterAction::Noop => continue,
        };

        let released = match outcome {
            Ok(released) => released,
            Err((kind, detail)) if is_safe_refusal(kind) => {
                counts.safety_skipped += 1;
                applied.refused.push(SkippedTransfer::from_match(
                    matched,
                    kind.as_str(),
                    &detail,
                    &[],
                    Some(input.club_ids),
                ));
                continue;
            }
            Err((_, detail)) => {
                return Err(apply_failed(
                    display_name(matched),
                    matched.action_type(),
                    &detail,
                ));
            }
        };

        if planned.action == RosterAction::ShirtUpdate {
            counts.shirt_numbers += 1;
        } else {
            counts.transfers += 1;
            changed_teams.extend(
                [planned.current_team_id, matched.from.team(), to_team]
                    .into_iter()
                    .flatten(),
            );
            touched.extend(
                [planned.current_team_id, matched.from.team(), to_team]
                    .into_iter()
                    .flatten()
                    .filter(|team| input.club_ids.contains(team)),
            );
        }
        if let Some(released) = released {
            counts.transfers += 1;
            let name = player_name(input.matcher, released);
            reporter.say(
                stage,
                format!(
                    "⚠ {} is full: {name} was released to make room for {}",
                    matched.matched_to_team,
                    display_name(matched)
                ),
            );
            applied.entries.push(made_room_entry(
                matched,
                display_name(matched),
                (released, name),
                input.native.transfer_metadata(released),
                input.dry_run,
            ));
        }
        applied.entries.push(transfer_entry(
            matched,
            planned.action,
            previous_shirt,
            native_metadata,
            input.dry_run,
        ));
    }

    applied.gameplan_changed = align_game_plans(edit, input, &touched, &changed_teams, reporter);
    let counts = &mut applied.counts;

    let current_rosters = roster_map(&edit.rosters());
    let captains = if !input.parts.captains || input.scrape.captain_updates.is_empty() {
        Vec::new()
    } else {
        plan_captain_updates(
            &input.scrape.captain_updates,
            input.matcher,
            &current_rosters,
            input.club_ids,
            &plan.fotmob_team_map,
            input.threshold,
            &plan.fotmob_player_ids,
        )
    };
    for captain in &captains {
        cancel.check(stage)?;
        let previous = edit.team_captain_player(captain.team_id);
        if previous == Some(captain.player_id) {
            continue;
        }
        if edit
            .set_team_captain(captain.team_id, captain.player_id)
            .is_err()
        {
            counts.safety_skipped += 1;
            reporter.say(
                stage,
                format!(
                    "⚠ Captain safety skip {}: {} is not in the current roster or game plan",
                    captain.source.club_name, captain.matched_player_name
                ),
            );
            continue;
        }
        counts.captains += 1;
        reporter.say(
            stage,
            format!(
                "Captain updated: {} → {}",
                captain.source.club_name, captain.matched_player_name
            ),
        );
        applied
            .entries
            .push(captain_entry(captain, previous, input.dry_run));
    }

    reporter.say(
        stage,
        format!(
            "Transfers applied: {}, shirt numbers changed: {}, captains changed: {}, tactical settings changed: {}, formations changed: {}, already current: {}, safety-skipped: {}",
            counts.transfers,
            counts.shirt_numbers,
            counts.captains,
            counts.tactics,
            counts.formations,
            counts.unchanged,
            counts.safety_skipped
        ),
    );
    Ok(applied)
}

/// Why a shirt number was not given, in words.
fn shirt_refusal(status: &ShirtStatus, number: u32, matcher: &dyn PlayerMatcher) -> String {
    let Some(other) = status.conflict_player else {
        return if status.reason.starts_with("duplicate_shirt_number") {
            format!("shirt #{number} is listed for several players of the club")
        } else {
            status.reason.clone()
        };
    };
    format!("shirt #{number} is worn by {}", player_name(matcher, other))
}

/// What the save calls a player.
fn player_name(matcher: &dyn PlayerMatcher, player_id: u32) -> String {
    let name = matcher.player_names(player_id).first();
    name.map_or_else(|| format!("player {player_id}"), |(_, name)| name.clone())
}

/// Classify every shirt update of `team` against the live roster.
fn shirt_batch_for(edit: &EditFile, plan: &Plan, team: u32) -> HashMap<usize, ShirtStatus> {
    let indices: Vec<usize> = plan
        .roster_actions
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.action == RosterAction::ShirtUpdate && item.matched.to.team() == Some(team)
        })
        .map(|(index, _)| index)
        .collect();
    let actions: Vec<&crate::planning::PlannedRosterAction> = indices
        .iter()
        .map(|&index| &plan.roster_actions[index])
        .collect();
    let statuses = plan_shirt_batch(edit, &actions, &HashSet::new());
    indices
        .into_iter()
        .zip(statuses)
        .filter_map(|(index, status)| Some((index, status?)))
        .collect()
}

/// Apply a team's clear shirt updates together (swaps allowed), in plan order.
fn sorted_batch_update(
    edit: &mut EditFile,
    team: u32,
    mut updates: Vec<(u32, u32)>,
) -> Result<(), fl_save::roster::RosterError> {
    // HashMap iteration order is arbitrary; the write order must not be.
    updates.sort_unstable();
    edit.update_player_shirt_numbers(team, &updates)
}

/// Re-pick the XI and bench of every club with a live squad snapshot or a
/// roster change by native rating, and repair every game plan. Returns
/// whether any game plan's bytes changed.
fn align_game_plans(
    edit: &mut EditFile,
    input: &ApplyInput<'_>,
    touched: &HashSet<u32>,
    changed_teams: &HashSet<u32>,
    reporter: &mut Reporter<'_>,
) -> bool {
    // Lineups on: every game plan is repaired, the aligned clubs re-picked.
    // Lineups off: only the clubs this run changed (roster moves, a new
    // formation) are repaired, as far as their integrity needs; no XI or
    // bench is re-picked and no other club is touched.
    let options = if input.parts.lineups {
        let mut align_teams = plan_lineup_clubs(
            &input.scrape.squad_snapshots,
            input.club_ids,
            &input.plan.fotmob_team_map,
        );
        align_teams.extend(touched);
        RepairOptions {
            preserve_existing_primary: true,
            align_teams,
            only_teams: None,
        }
    } else {
        if changed_teams.is_empty() {
            return false;
        }
        RepairOptions {
            preserve_existing_primary: true,
            align_teams: HashSet::new(),
            only_teams: Some(changed_teams.clone()),
        }
    };
    let metrics = edit.repair_game_plans(&options);
    if metrics.changed_game_plans == 0 {
        return false;
    }
    let mut parts: Vec<String> = metrics
        .entries()
        .into_iter()
        .filter(|(key, value)| *key != "checked_game_plans" && *value > 0)
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    parts.sort();
    reporter.say(
        Stage::Applying,
        format!(
            "Game-plan repairs: {} clubs changed ({})",
            metrics.changed_game_plans,
            parts.join(", ")
        ),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{MADE_ROOM, MADE_ROOM_FOR};
    use crate::matcher::NameMatcher;
    use crate::planning::{MatchedTransfer, PlannedRosterAction, Side};
    use crate::test_support::base_save;
    use fl_save::model::Position;
    use fl_sources::model::{Transfer, TransferType};

    fn run_plan(
        edit: &mut EditFile,
        actions: Vec<PlannedRosterAction>,
        cancel: &CancelToken,
    ) -> Result<Applied, UpdateError> {
        let plan = Plan {
            roster_actions: actions,
            ..Plan::default()
        };
        let scrape = ScrapeResult::default();
        let matcher = NameMatcher::new(std::iter::empty(), HashMap::new(), std::iter::empty());
        let native = NativeData::default();
        let club_ids: HashSet<u32> = edit.club_team_ids().iter().copied().collect();
        let input = ApplyInput {
            plan: &plan,
            scrape: &scrape,
            matcher: &matcher,
            native: &native,
            club_ids: &club_ids,
            threshold: 80.0,
            allow_overflow_release: true,
            dry_run: false,
            parts: UpdateParts::FULL,
        };
        let mut sink = |_: Progress| {};
        apply(edit, &input, cancel, &mut Reporter::new(&mut sink))
    }

    /// A move of a player who is not on the planned source club.
    fn stale_move(edit: &EditFile) -> PlannedRosterAction {
        let clubs: Vec<u32> = edit.club_team_ids().iter().copied().take(3).collect();
        let (from, to, other) = (clubs[0], clubs[1], clubs[2]);
        let player = edit.roster(other).unwrap().roster().next().unwrap();
        let mut matched = MatchedTransfer::new(Default::default());
        matched.player_id = Some(player);
        matched.from = Side::Team(from);
        matched.to = Side::Team(to);
        PlannedRosterAction::new(matched, RosterAction::Move, Some(from))
    }

    #[test]
    fn a_save_that_no_longer_matches_the_plan_skips_the_event() {
        let Some(mut edit) = base_save() else { return };
        let action = stale_move(&edit);
        let applied = run_plan(&mut edit, vec![action], &CancelToken::new()).unwrap();
        assert_eq!(applied.counts.safety_skipped, 1);
        assert_eq!(applied.counts.transfers, 0);
        assert!(applied.entries.is_empty());
        assert_eq!(applied.refused.len(), 1);
        assert_eq!(applied.refused[0].reason, "source_player_missing");
    }

    #[test]
    fn a_player_released_to_make_room_is_on_record() {
        let Some(mut edit) = base_save() else { return };
        let mut clubs: Vec<u32> = edit.club_team_ids().iter().copied().collect();
        clubs.sort_unstable();
        let (club, others) = (clubs[0], &clubs[1..]);
        let roster = |edit: &EditFile, club: u32| -> Vec<u32> {
            edit.roster(club).unwrap().roster().collect()
        };
        // One player of each other club, until this one is full.
        let mut joining = others.iter().filter_map(|&other| {
            let players = roster(&edit, other);
            (players.len() > 20).then(|| (other, players[players.len() - 1]))
        });
        let missing = 40 - roster(&edit, club).len();
        let fillers: Vec<(u32, u32)> = joining.by_ref().take(missing).collect();
        let (from, signing) = joining.next().unwrap();
        for (other, player) in fillers {
            let request = MoveRequest::new(player, other, club);
            edit.move_player(&request).unwrap();
        }
        edit.reset_session();
        let before = roster(&edit, club);
        assert_eq!(before.len(), 40);

        let mut matched = MatchedTransfer::new(Default::default());
        matched.player_id = Some(signing);
        matched.matched_player_name = "New Signing".to_owned();
        matched.matched_to_team = "Full Club".to_owned();
        matched.from = Side::Team(from);
        matched.to = Side::Team(club);
        let action = PlannedRosterAction::new(matched, RosterAction::Move, Some(from));
        let applied = run_plan(&mut edit, vec![action], &CancelToken::new()).unwrap();

        let after = roster(&edit, club);
        let gone = before.iter().find(|player| !after.contains(player));
        let gone = *gone.expect("somebody made room");
        assert_eq!(applied.counts.transfers, 2);
        let [release, transfer] = applied.entries.as_slice() else {
            panic!("{:?}", applied.entries);
        };
        assert!(release.is_roster_release());
        assert_eq!(release.transfer_type, MADE_ROOM);
        assert_eq!((release.player_id, release.from_team_id), (gone, club));
        assert_eq!(release.from_team, "Full Club");
        assert_eq!((release.to_team_id, release.confidence), (0, 100.0));
        assert_eq!(release.native_metadata[MADE_ROOM_FOR], "New Signing");
        assert_eq!(transfer.player_id, signing);
    }

    #[test]
    fn a_refused_shirt_number_says_who_wears_it() {
        let Some(mut edit) = base_save() else { return };
        let club = *edit.club_team_ids().iter().min().unwrap();
        let players: Vec<u32> = edit.roster(club).unwrap().roster().take(3).collect();
        let [wearer, second, third] = players[..] else {
            panic!("{players:?}");
        };
        let worn = u32::from(edit.player_shirt_number(club, wearer).unwrap());
        let wants = |player: u32, number: u32| {
            let mut matched = MatchedTransfer::new(Transfer {
                transfer_type: TransferType::ShirtNumberUpdate,
                shirt_number: Some(number),
                ..Transfer::default()
            });
            matched.player_id = Some(player);
            matched.to = Side::Team(club);
            PlannedRosterAction::new(matched, RosterAction::ShirtUpdate, Some(club))
        };
        let mut details = |actions| {
            let applied = run_plan(&mut edit, actions, &CancelToken::new()).unwrap();
            assert_eq!(applied.counts.shirt_numbers, 0);
            let rows = applied.refused.into_iter();
            rows.map(|row| (row.reason, row.detail)).collect::<Vec<_>>()
        };
        let refused = |detail: String| ("shirt_number_taken".to_owned(), detail);
        assert_eq!(
            details(vec![wants(second, worn)]),
            [refused(format!("shirt #{worn} is worn by player {wearer}"))]
        );
        let twice = "shirt #99 is listed for several players of the club".to_owned();
        assert_eq!(
            details(vec![wants(second, 99), wants(third, 99)]),
            [refused(twice.clone()), refused(twice)]
        );
    }

    /// Releasing a club's last goalkeeper (a live squad that lists keepers the
    /// save cannot match) skips that event; it must not fail the whole run.
    #[test]
    fn a_refused_last_goalkeeper_skips_the_event() {
        assert!(is_safe_refusal(RosterErrorKind::LastGoalkeeper));
    }

    /// Somebody the plan counts on did not come.
    #[test]
    fn nobody_leaves_a_club_that_has_no_more_than_it_needs() {
        let Some(mut edit) = base_save() else { return };
        let mut clubs: Vec<u32> = edit.club_team_ids().iter().copied().collect();
        clubs.sort_unstable();
        let (club, other) = (clubs[0], clubs[1]);
        let players: Vec<u32> = edit.roster(club).unwrap().roster().collect();
        let keeps_goal = |&player: &u32| edit.player_position(player) == Some(Position::Gk);
        let (keepers, mut others): (Vec<u32>, Vec<u32>) =
            players.iter().copied().partition(keeps_goal);
        let spare = others.split_off(MIN_CLUB_ROSTER_SIZE + 1 - keepers.len());
        for player in spare {
            edit.release_player(player, club).unwrap();
        }
        let leaves = |player: u32, action: RosterAction| {
            let mut matched = MatchedTransfer::new(Transfer::default());
            matched.player_id = Some(player);
            matched.from = Side::Team(club);
            if action == RosterAction::Move {
                matched.to = Side::Team(other);
            }
            PlannedRosterAction::new(matched, action, Some(club))
        };
        for action in [RosterAction::Release, RosterAction::Move] {
            let mut edit = EditFile::from_bytes(edit.bytes().to_vec()).unwrap();
            let actions = others[..2].iter().map(|&player| leaves(player, action));
            let applied = run_plan(&mut edit, actions.collect(), &CancelToken::new()).unwrap();
            assert_eq!(applied.counts.transfers, 1, "{action:?}");
            let refused = applied.refused.iter().map(|row| row.reason.as_str());
            assert_eq!(refused.collect::<Vec<_>>(), ["roster_minimum"]);
            assert_eq!(edit.roster(club).unwrap().roster().count(), 16);
            assert!(edit.validate_integrity().is_valid());
        }
    }

    #[test]
    fn rounds_add_up_changes_but_the_latest_round_describes_the_save() {
        let counts = |transfers, unchanged, safety_skipped| ChangeCounts {
            transfers,
            unchanged,
            safety_skipped,
            ..ChangeCounts::default()
        };
        let round = |transfers, unchanged, safety_skipped| Applied {
            counts: counts(transfers, unchanged, safety_skipped),
            ..Applied::default()
        };
        let formation = |club, formation: &str| BTreeMap::from([(club, formation.to_owned())]);
        let mut total = Applied::default();
        total.absorb(Applied {
            formations: formation(7, "4-4-2"),
            ..round(5, 100, 7)
        });
        total.absorb(Applied {
            formations: formation(8, "4-3-3"),
            ..round(3, 108, 4)
        });
        total.absorb(round(0, 111, 4));
        assert_eq!(total.counts, counts(8, 111, 4));
        assert_eq!(total.formations.len(), 2);
        assert!(total.is_effective());
        assert!(!round(0, 1, 0).is_effective());
    }

    #[test]
    fn cancellation_stops_applying() {
        let Some(mut edit) = base_save() else { return };
        let action = stale_move(&edit);
        let before = edit.bytes().to_vec();
        let token = CancelToken::new();
        token.request();
        let error = run_plan(&mut edit, vec![action], &token).unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled);
        assert_eq!(edit.bytes(), before, "nothing was applied");
    }
}
