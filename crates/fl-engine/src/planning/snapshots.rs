//! Moves and releases derived from live squad snapshots.

use std::collections::{HashMap, HashSet};

use fl_sources::fotmob::team_page_url;
use fl_sources::model::{SquadMember, SquadSnapshot, Transfer, TransferType, VerificationStatus};

use super::identity::{IdentityMap, MIN_SQUAD_MEMBERS, SquadIdentities, positive};
use super::ports::{ClubIdentity, PlayerMatcher};
use super::reports::Departures;
use super::roster_sim::RosterSim;
use super::skipped::{HeldRelease, SkippedTransfer};
use super::teams::resolve_snapshot_club;
use super::types::{MatchedTransfer, Side};

/// A snapshot must confirm at least this share of the current roster before
/// it may release anyone.
const MIN_CURRENT_SQUAD_MATCH_RATIO: f64 = 0.75;

/// So many players of the save's roster, and this share of it, show that a
/// live squad is the club's own, however outdated the save may be. Who is in
/// it then plays there.
const MIN_OWN_PLAYERS: usize = 5;
const MIN_OWN_RATIO: f64 = 0.25;

/// Up to this age (as of today) a player missing from the live squad more
/// likely is in the academy than gone. Of the game's players aged 16 to 22,
/// 55% to 14% are missing, of those over 23 a steady 7%.
const MAX_ACADEMY_AGE: u32 = 23;

/// Quality of one provider snapshot against the current local roster.
#[derive(Debug, Clone)]
pub struct SnapshotCoverage<'a> {
    pub snapshot: &'a SquadSnapshot,
    pub team_id: u32,
    pub team_name: String,
    pub current_player_ids: HashSet<u32>,
    pub snapshot_player_ids: HashSet<u32>,
    /// The squad is the club's own: its members belong to the club.
    pub own: bool,
    /// The save's roster is close to it: whoever is missing has left.
    pub healthy: bool,
}

/// Coverage per save club, in snapshot order.
#[derive(Debug, Default)]
pub struct CoverageSet<'a> {
    items: Vec<SnapshotCoverage<'a>>,
}

impl<'a> CoverageSet<'a> {
    pub fn get(&self, team_id: u32) -> Option<&SnapshotCoverage<'a>> {
        self.items.iter().find(|item| item.team_id == team_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &SnapshotCoverage<'a>> {
        self.items.iter()
    }

    /// The club of every player whom exactly one live squad has, as far as
    /// that squad is the club's own. He is there, so the events around him can
    /// only tell how he came there.
    pub fn live_clubs(&self, identities: &SquadIdentities) -> HashMap<u32, u32> {
        let mut clubs: HashMap<u32, Option<u32>> = HashMap::new();
        for (&club, players) in &identities.live_squad_ids {
            for &player in players {
                let only = clubs.entry(player);
                only.and_modify(|club| *club = None).or_insert(Some(club));
            }
        }
        clubs
            .into_iter()
            .filter_map(|(player, club)| Some((player, club?)))
            .filter(|(_, club)| self.get(*club).is_some_and(|squad| squad.own))
            .collect()
    }
}

/// Classify snapshots before allowing destructive roster reconciliation.
pub fn build_snapshot_roster_coverage<'a>(
    matcher: &dyn PlayerMatcher,
    sim: &RosterSim,
    club_ids: &HashSet<u32>,
    snapshots: &'a [SquadSnapshot],
    identities: &SquadIdentities,
    club_identity: Option<&dyn ClubIdentity>,
) -> CoverageSet<'a> {
    let mut set = CoverageSet::default();
    let mut seen_team_ids: HashSet<u32> = HashSet::new();

    for snapshot in snapshots {
        if snapshot.members.len() < MIN_SQUAD_MEMBERS {
            continue;
        }
        let Some(fotmob_team_id) = positive(Some(snapshot.team_id_fotmob)) else {
            continue;
        };
        let Some(team_id) =
            resolve_snapshot_club(matcher, club_identity, fotmob_team_id, &snapshot.club_name)
        else {
            continue;
        };
        if !club_ids.contains(&team_id) || !seen_team_ids.insert(team_id) {
            continue;
        }

        let current_ids: HashSet<u32> = sim
            .roster(team_id)
            .unwrap_or(&[])
            .iter()
            .copied()
            .filter(|&p| p > 0)
            .collect();
        let live = identities.live_squad_ids.get(&team_id);
        let snapshot_player_ids: HashSet<u32> = live
            .map(|live| live.intersection(&current_ids).copied().collect())
            .unwrap_or_default();

        let confirmed = |at_least: usize, ratio: f64| {
            let share = (current_ids.len() as f64 * ratio).ceil() as usize;
            snapshot_player_ids.len() >= at_least.max(share)
        };
        let own = confirmed(MIN_OWN_PLAYERS, MIN_OWN_RATIO);
        let healthy = confirmed(MIN_SQUAD_MEMBERS, MIN_CURRENT_SQUAD_MATCH_RATIO);
        if !healthy {
            tracing::warn!(
                "Skipping roster reconciliation for {} ({team_id}): only {}/{} current roster \
                 players matched",
                snapshot.club_name,
                snapshot_player_ids.len(),
                current_ids.len()
            );
        }
        set.items.push(SnapshotCoverage {
            snapshot,
            team_id,
            team_name: snapshot.club_name.clone(),
            current_player_ids: current_ids,
            snapshot_player_ids,
            own,
            healthy,
        });
    }
    set
}

fn first_shirt_update(matched: &[MatchedTransfer]) -> usize {
    matched
        .iter()
        .position(MatchedTransfer::is_shirt_update)
        .unwrap_or(matched.len())
}

fn team_label(matcher: &dyn PlayerMatcher, team_id: u32) -> String {
    let name = matcher.team_name(team_id);
    if name.is_empty() {
        format!("Team {team_id}")
    } else {
        name.to_owned()
    }
}

/// Create safe moves and destination-only registrations from snapshots.
///
/// Every live-squad player who sits elsewhere in the save but cannot be moved
/// safely is recorded in `skipped` with a reason code.
#[allow(clippy::too_many_arguments)]
pub fn append_current_squad_moves(
    matched: &mut Vec<MatchedTransfer>,
    matcher: &dyn PlayerMatcher,
    sim: &mut RosterSim,
    club_ids: &HashSet<u32>,
    identity_map: &IdentityMap<'_>,
    snapshot_identities: &SquadIdentities,
    club_identity: Option<&dyn ClubIdentity>,
    coverage: &CoverageSet<'_>,
    skipped: &mut Vec<SkippedTransfer>,
) {
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let mut uncovered_source_ids: HashSet<u32> = HashSet::new();
    let mut destination_cache: HashMap<i64, Option<u32>> = HashMap::new();

    for (fotmob_player_id, observations) in identity_map.iter() {
        let Some(&player_id) = snapshot_identities.fotmob_to_pes.get(&fotmob_player_id) else {
            continue;
        };

        // (destination, raw fotmob team id, member)
        let mut destination_observations: Vec<(u32, i64, &SquadMember)> = Vec::new();
        let mut destination_ids: Vec<u32> = Vec::new();
        for observation in observations {
            let Some(team_id) = positive(Some(observation.fotmob_team_id)) else {
                continue;
            };
            let destination = *destination_cache.entry(team_id).or_insert_with(|| {
                resolve_snapshot_club(matcher, club_identity, team_id, observation.club_name)
            });
            let Some(destination) = destination else {
                continue;
            };
            if !destination_ids.contains(&destination) {
                destination_ids.push(destination);
            }
            destination_observations.push((
                destination,
                observation.fotmob_team_id,
                observation.member,
            ));
        }

        let save_destination_ids: Vec<u32> = destination_ids
            .iter()
            .copied()
            .filter(|id| club_ids.contains(id))
            .collect();
        if save_destination_ids.is_empty() {
            continue;
        }
        let current_clubs: Vec<u32> = sim.clubs_of(player_id).to_vec();
        let first_member = destination_observations
            .iter()
            .find(|(team, _, _)| save_destination_ids.contains(team))
            .map(|(_, _, member)| *member)
            .expect("a save destination has an observation");

        let current_label = || {
            let labels: Vec<String> = current_clubs
                .iter()
                .map(|&team| team_label(matcher, team))
                .collect();
            if labels.is_empty() {
                "Free Agent".to_owned()
            } else {
                labels.join(", ")
            }
        };
        let mut record =
            |reason: &str, detail: &str, destination_name: &str, candidates: &[String]| {
                skipped.push(SkippedTransfer::snapshot(
                    first_member,
                    fotmob_player_id,
                    &current_label(),
                    destination_name,
                    reason,
                    detail,
                    candidates,
                ));
            };

        if destination_ids.len() != 1 {
            if !save_destination_ids
                .iter()
                .all(|id| current_clubs.contains(id))
            {
                let mut sorted = destination_ids.clone();
                sorted.sort_unstable();
                let names: Vec<String> = sorted.iter().map(|&t| team_label(matcher, t)).collect();
                record(
                    "snapshot_conflicting_clubs",
                    "player appears in several live squads",
                    &names.join(", "),
                    &names,
                );
            }
            continue;
        }
        let destination_id = destination_ids[0];
        let destination_label = team_label(matcher, destination_id);

        if current_clubs.contains(&destination_id) && current_clubs.len() == 1 {
            continue;
        }
        if current_clubs.len() > 1 {
            let labels: Vec<String> = current_clubs
                .iter()
                .map(|&t| team_label(matcher, t))
                .collect();
            record(
                "duplicate_registration",
                &format!("save registers player at {}", labels.join(", ")),
                &destination_label,
                &labels,
            );
            continue;
        }
        let source_id = current_clubs.first().copied();

        let Some(destination_coverage) = coverage.get(destination_id) else {
            record(
                "snapshot_incomplete",
                "destination live squad is incomplete or duplicated",
                &destination_label,
                &[],
            );
            continue;
        };
        // Whoever is in a club's own live squad plays there, however outdated
        // its roster in the save is. A squad that may be another club's is
        // enough only to register somebody whom no club has.
        if !destination_coverage.own
            && !destination_coverage.current_player_ids.is_empty()
            && source_id.is_some()
        {
            record(
                "snapshot_coverage_low",
                &format!(
                    "{}/{} destination roster players confirmed by live squad",
                    destination_coverage.snapshot_player_ids.len(),
                    destination_coverage.current_player_ids.len()
                ),
                &destination_label,
                &[],
            );
            continue;
        }
        if let Some(source) = source_id
            && coverage.get(source).is_none()
            && !destination_coverage.own
        {
            if uncovered_source_ids.insert(source) {
                tracing::warn!(
                    "Skipping current-squad moves from {} ({source}): source roster snapshot is \
                     missing",
                    team_label(matcher, source)
                );
            }
            record(
                "source_snapshot_missing",
                "source club has no live squad and destination coverage is low",
                &destination_label,
                &[],
            );
            continue;
        }
        if seen.contains(&(player_id, destination_id)) {
            continue;
        }

        let source_name = match source_id {
            Some(source) => matcher.team_name(source).to_owned(),
            None => "Free Agent".to_owned(),
        };
        let destination_name = matcher.team_name(destination_id).to_owned();
        if (source_id.is_some() && source_name.is_empty()) || destination_name.is_empty() {
            record(
                "team_name_missing",
                "save club has no loaded name",
                &destination_label,
                &[],
            );
            continue;
        }
        seen.insert((player_id, destination_id));
        let (_, raw_team_id, member) = destination_observations[0];
        let source_url = team_page_url(raw_team_id);
        let transfer = Transfer {
            player_name: member.player_name.clone(),
            from_club: source_name.clone(),
            to_club: destination_name.clone(),
            transfer_type: TransferType::SquadRegistration,
            shirt_number: member.shirt_number,
            position: member.position.clone(),
            age: member.age,
            nationality: member.nationality.clone(),
            to_club_id_fotmob: Some(raw_team_id),
            player_id_fotmob: Some(fotmob_player_id),
            from_club_full_name: source_name.clone(),
            to_club_full_name: destination_name.clone(),
            source_urls: vec![source_url.clone()],
            proof_urls: vec![source_url],
            verification_status: VerificationStatus::Enabled,
            infer_from_current_roster: source_id.is_some(),
            ..Transfer::default()
        };
        let mut moved = MatchedTransfer::new(transfer);
        moved.player_id = Some(player_id);
        moved.from = source_id.map_or(Side::Outside, Side::Team);
        moved.to = Side::Team(destination_id);
        moved.player_confidence = 100.0;
        moved.from_confidence = 100.0;
        moved.to_confidence = 100.0;
        moved.matched_player_name = snapshot_identities
            .names
            .get(&fotmob_player_id)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| member.player_name.clone());
        moved.matched_from_team = source_name;
        moved.matched_to_team = destination_name;
        let insert_at = first_shirt_update(matched);
        matched.insert(insert_at, moved);
        if let Some(source) = source_id {
            sim.remove(source, player_id);
        }
        sim.add(destination_id, player_id);
    }
}

/// Insert safe releases before shirt updates: of whoever is missing from a
/// healthy snapshot, and of those among the reported `departures`. Only a whole
/// squad tells who is missing.
///
/// Whoever `arrived` at the club lately stays, listed or not. Absence from a
/// live squad does not always mean that a player left the club either (see
/// [`HeldRelease`]). Then he stays, and `skipped` says why.
#[allow(clippy::too_many_arguments)]
pub fn append_current_squad_releases(
    matched: &mut Vec<MatchedTransfer>,
    matcher: &dyn PlayerMatcher,
    sim: &RosterSim,
    identities: &SquadIdentities,
    coverage: &CoverageSet<'_>,
    arrived: &HashSet<(u32, u32)>,
    departures: &Departures<'_>,
    player_names: &HashMap<u32, String>,
    unread_clubs: usize,
    skipped: &mut Vec<SkippedTransfer>,
) {
    let held = |team_id: u32, player_id: u32, current: &[u32], is_reported: bool| {
        let age = matcher.player_facts(player_id).age;
        let undecided = identities.undecided.get(&team_id);
        if undecided.is_some_and(|players| players.contains(&player_id)) {
            return Some(HeldRelease::SimilarName);
        }
        if let Some(club) = departures.to_unseen(team_id, player_id, current) {
            return Some(HeldRelease::JoinedUnseen(club));
        }
        if is_reported {
            return None;
        }
        let others = identities.other_names.get(&team_id);
        let other_name = others.and_then(|names| names.get(&player_id));
        match identities.ages.today(age) {
            age @ 1..=MAX_ACADEMY_AGE => Some(HeldRelease::Young(age)),
            _ if other_name.is_some() => other_name.cloned().map(HeldRelease::OtherName),
            _ if unread_clubs > 0 => Some(HeldRelease::ClubsUnread(unread_clubs)),
            _ => None,
        }
    };
    // Whoever leaves anyway, now or later.
    let mut released_routes: HashSet<(u32, u32)> = matched
        .iter()
        .filter(|m| m.is_release() && (m.skip.is_none() || m.is_awaited()))
        .filter_map(|m| Some((m.player_id?, m.from.team()?)))
        .collect();
    let mut insert_at = first_shirt_update(matched);

    let whole = |item: &&SnapshotCoverage<'_>| item.own && item.snapshot.complete;
    for item in coverage.iter().filter(whole) {
        let team_id = item.team_id;
        let current = sim.roster(team_id).unwrap_or(&[]);
        let listed = identities.live_squad_ids.get(&team_id);
        let mut leaving: Vec<u32> = current
            .iter()
            .copied()
            .filter(|player| listed.is_none_or(|listed| !listed.contains(player)))
            .filter(|&player| player > 0)
            .collect();
        leaving.sort_unstable();
        for player_id in leaving {
            let route = (player_id, team_id);
            if released_routes.contains(&route) || arrived.contains(&route) {
                continue;
            }
            let reported = departures.of(team_id, player_id, current);
            if !item.healthy && reported.is_empty() {
                continue;
            }
            let player_name = player_names
                .get(&player_id)
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Player {player_id}"));
            if let Some(held) = held(team_id, player_id, current, !reported.is_empty()) {
                skipped.push(SkippedTransfer::held_release(
                    &player_name,
                    &item.team_name,
                    held,
                ));
                continue;
            }
            let mut transfer = Transfer {
                player_name: player_name.clone(),
                from_club: item.team_name.clone(),
                to_club: "Free Agent".to_owned(),
                transfer_type: TransferType::SquadRelease,
                from_club_id_fotmob: Some(item.snapshot.team_id_fotmob),
                from_club_full_name: item.team_name.clone(),
                source_urls: vec![item.snapshot.source_url.clone()],
                proof_urls: vec![item.snapshot.source_url.clone()],
                verification_status: VerificationStatus::Enabled,
                infer_from_current_roster: true,
                ..Transfer::default()
            };
            for report in reported {
                add_missing(&mut transfer.sources, &report.sources);
                add_missing(&mut transfer.source_urls, &report.source_urls);
                add_missing(&mut transfer.proof_urls, &report.proof_urls);
            }
            let mut release = MatchedTransfer::new(transfer);
            release.player_id = Some(player_id);
            release.from = Side::Team(team_id);
            release.from_confidence = 100.0;
            release.player_confidence = 100.0;
            release.matched_player_name = player_name;
            release.matched_from_team = item.team_name.clone();
            matched.insert(insert_at, release);
            insert_at += 1;
            released_routes.insert((player_id, team_id));
        }
    }
}

fn add_missing(all: &mut Vec<String>, more: &[String]) {
    for item in more {
        if !all.contains(item) {
            all.push(item.clone());
        }
    }
}

/// Let players go from the club the save has them at. Older news of this run
/// may have taken one to a club that has let go of him since: he never gets
/// there. If the live squad of his own club is not known (`is_seen`), he may
/// be back there, and stays. Returns those players; what the news says about
/// them is over.
pub(super) fn release_directly(
    matched: &mut Vec<MatchedTransfer>,
    matcher: &dyn PlayerMatcher,
    saved: &RosterSim,
    is_seen: impl Fn(u32) -> bool,
    skipped: &mut Vec<SkippedTransfer>,
) -> HashSet<u32> {
    let mut gone: HashSet<u32> = HashSet::new();
    matched.retain_mut(|item| {
        let (Some(player_id), Some(club)) = (item.player_id, item.from.team()) else {
            return true;
        };
        if item.transfer.transfer_type != TransferType::SquadRelease {
            return true;
        }
        match *saved.clubs_of(player_id) {
            [] => {
                gone.insert(player_id);
                false
            }
            [at] if at != club => {
                gone.insert(player_id);
                let name = team_label(matcher, at);
                if !is_seen(at) {
                    let held = HeldRelease::OwnClubUnseen(team_label(matcher, club));
                    let player = &item.matched_player_name;
                    skipped.push(SkippedTransfer::held_release(player, &name, held));
                    return false;
                }
                item.from = Side::Team(at);
                item.matched_from_team.clone_from(&name);
                item.transfer.from_club.clone_from(&name);
                item.transfer.from_club_full_name = name;
                item.transfer.from_club_id_fotmob = None;
                true
            }
            _ => true,
        }
    });
    gone
}
