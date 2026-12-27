//! What the dates of a move say about where its player is today.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, NaiveDate};
use fl_sources::dates::parse_iso_date;
use fl_sources::model::Transfer;

use super::identity::{IdentityMap, positive};
use super::skipped::{LOAN_OVER, NOT_YET_EFFECTIVE, STILL_IN_SQUAD};
use super::types::{HistoryEntry, MatchSkip, MatchedTransfer, Side};

/// How long a live squad may do without a new player. Nearly all are listed
/// after a month; who is not has moved on, or never came.
pub const ARRIVAL_GRACE_DAYS: i64 = 30;

/// `date` is less than [`ARRIVAL_GRACE_DAYS`] ago, still to come or unknown.
fn is_recent(date: &str, today: NaiveDate) -> bool {
    parse_iso_date(date).is_none_or(|day| day >= today - Duration::days(ARRIVAL_GRACE_DAYS))
}

/// The day before today on which the loan ended.
pub(super) fn end(transfer: &Transfer, today: NaiveDate) -> Option<NaiveDate> {
    parse_iso_date(&transfer.ends).filter(|&day| day < today)
}

/// Whether by its dates the deal holds today.
pub(super) fn is_in_force(transfer: &Transfer, today: NaiveDate) -> bool {
    let is_ahead = parse_iso_date(transfer.effective_date()).is_some_and(|day| day > today);
    !is_ahead && end(transfer, today).is_none()
}

/// Tells which deals have put their player at the new club.
pub(super) struct Calendar<'a> {
    squads: &'a IdentityMap<'a>,
    /// When a club last let a player go, by `(player, club)` FotMob ids.
    exits: HashMap<(i64, i64), NaiveDate>,
    today: NaiveDate,
}

impl<'a> Calendar<'a> {
    pub(super) fn new(
        transfers: &[Transfer],
        squads: &'a IdentityMap<'a>,
        today: NaiveDate,
    ) -> Self {
        let mut exits: HashMap<(i64, i64), NaiveDate> = HashMap::new();
        for transfer in transfers {
            if let Some(player) = positive(transfer.player_id_fotmob)
                && let Some(club) = positive(transfer.from_club_id_fotmob)
                && let Some(day) = parse_iso_date(transfer.effective_date())
            {
                let last = exits.entry((player, club)).or_insert(day);
                *last = day.max(*last);
            }
        }
        Self {
            squads,
            exits,
            today,
        }
    }

    /// Why the player is not at his new club: its live squad does not have
    /// him, and
    /// - the deal starts after today, and he has not left the old club either,
    ///   or
    /// - it was a loan, which has ended. (FotMob calls it a loan as well when
    ///   somebody is called back from one, only to be sent elsewhere.)
    pub(super) fn objection(&self, transfer: &Transfer) -> Option<MatchSkip> {
        let player = positive(transfer.player_id_fotmob);
        let clubs: Vec<i64> = player
            .into_iter()
            .flat_map(|player| self.squads.clubs_of(player))
            .collect();
        let destination = positive(transfer.to_club_id_fotmob);
        if destination.is_some_and(|club| clubs.contains(&club)) {
            return None;
        }
        let starts = parse_iso_date(&transfer.starts).filter(|&day| day > self.today);
        let (reason, detail) = if let Some(day) = starts {
            let has_left = clubs.is_empty()
                && transfer
                    .from_club_id_fotmob
                    .is_some_and(|club| self.squads.has_squad_of(club));
            if has_left {
                return None;
            }
            (NOT_YET_EFFECTIVE, format!("Starts {day}; applied then"))
        } else {
            let day = end(transfer, self.today)?;
            let since = parse_iso_date(transfer.effective_date());
            let exit = player.zip(destination).and_then(|key| self.exits.get(&key));
            let has_moved_on = exit.is_some_and(|&day| since.is_none_or(|since| day >= since));
            if has_moved_on {
                return None;
            }
            (LOAN_OVER, format!("The loan ended on {day}"))
        };
        Some(MatchSkip {
            reason: reason.to_owned(),
            detail,
            candidates: Vec::new(),
        })
    }
}

/// Hold back the latest news of players whom the live squad of the club they
/// are said to have left still has. Older news of that kind is history: he
/// came back since, mostly from a loan.
pub(super) fn hold_contradicted_news(
    matched: &mut [MatchedTransfer],
    live_clubs: &HashMap<u32, u32>,
    today: NaiveDate,
) {
    let mut settled: HashSet<u32> = HashSet::new();
    for item in matched.iter_mut().rev() {
        if item.is_shirt_update() || !item.is_fully_matched() {
            continue;
        }
        let Some((player_id, &club)) = item
            .player_id
            .and_then(|player| Some((player, live_clubs.get(&player)?)))
        else {
            continue;
        };
        let is_latest = settled.insert(player_id);
        if is_latest
            && item.from == Side::Team(club)
            && item.to != Side::Team(club)
            && is_recent(item.transfer.effective_date(), today)
        {
            item.skip = Some(MatchSkip {
                reason: STILL_IN_SQUAD.to_owned(),
                detail: "his old club's live squad still has him".to_owned(),
                candidates: Vec::new(),
            });
        }
    }
}

/// `(player, club)` of everybody who joined so lately that the club's live
/// squad may not have him yet, by the news or by the transfer log.
pub(super) fn recent_arrivals(
    matched: &[MatchedTransfer],
    history: &[HistoryEntry],
    today: NaiveDate,
) -> HashSet<(u32, u32)> {
    let news = matched
        .iter()
        .filter(|item| !item.is_shirt_update())
        .filter(|item| is_recent(item.transfer.effective_date(), today))
        .filter_map(|item| Some((item.player_id?, item.to.team()?)));
    let log = history
        .iter()
        .filter(|entry| !entry.transfer_date.is_empty() && is_recent(&entry.transfer_date, today))
        .filter_map(|entry| Some((entry.player_id?, entry.to_team_id?)));
    news.chain(log).collect()
}
