//! What the sources say about who went where.
//!
//! A lone report is no news. But it tells where the save may still have
//! somebody whom a live squad lists, and it can bear out that a player whom
//! his club's live squad lacks has left: the squad alone does not prove that,
//! since FotMob leaves out the academy and the save may be years behind.

use std::collections::{BTreeSet, HashMap};

use chrono::{Duration, NaiveDate};
use fl_sources::dates::parse_iso_date;
use fl_sources::model::Transfer;
use fl_sources::wikipedia::window_of_page;

use super::identity::{Judge, Person, positive};
use super::ports::{ClubIdentity, PlayerMatcher};
use super::teams::{is_non_club_label, match_transfer_team, may_mean, stays_at_club};
use super::timing::{end, is_in_force};
use super::types::Side;

/// Sources date one deal up to this far apart: some by its announcement, some
/// by its first day.
const DATES_APART: Duration = Duration::days(30);

/// A transfer from or to a club of the save.
pub struct Report<'a> {
    pub transfer: &'a Transfer,
    pub from: Side,
    pub to: Side,
    /// He only went to another team of the save club he was at.
    stays: bool,
    pub(super) person: Person<'a>,
}

impl<'a> Report<'a> {
    /// `None` for transfers that have nothing to do with the save.
    fn new(
        matcher: &dyn PlayerMatcher,
        identity: Option<&dyn ClubIdentity>,
        transfer: &'a Transfer,
    ) -> Option<Self> {
        let club = |name: &str, full_name: &str, id: Option<i64>| {
            match_transfer_team(matcher, name, full_name, id, identity).side
        };
        let from = club(
            &transfer.from_club,
            &transfer.from_club_full_name,
            transfer.from_club_id_fotmob,
        );
        let to = club(
            &transfer.to_club,
            &transfer.to_club_full_name,
            transfer.to_club_id_fotmob,
        );
        let stays = |club: u32| stays_at_club(matcher, identity, transfer, club);
        (from != to && (from.is_team() || to.is_team())).then(|| Self {
            transfer,
            from,
            to,
            stays: !to.is_team() && from.team().is_some_and(stays),
            person: Person::of_transfer(transfer),
        })
    }

    fn date(&self) -> Option<NaiveDate> {
        parse_iso_date(self.transfer.effective_date())
    }

    /// The days between which the deal was done.
    fn period(&self) -> (NaiveDate, NaiveDate) {
        if let Some(day) = self.date() {
            return (day - DATES_APART, day + DATES_APART);
        }
        let mut pages = self.transfer.source_urls.iter();
        pages
            .find_map(|url| window_of_page(url))
            .unwrap_or((NaiveDate::MIN, NaiveDate::MAX))
    }

    /// Whether whoever left a club of the save for this destination is not
    /// there any more. `None`: he may have joined another club of the save, and
    /// nobody can tell.
    fn is_farewell(&self, clubs: &SeenClubs<'_>) -> Option<bool> {
        let destination = &self.transfer.to_club;
        match self.to {
            Side::Team(club) => clubs.has(club).then_some(true),
            _ if is_non_club_label(destination) => Some(true),
            _ if self.stays => Some(false),
            Side::Outside => Some(true),
            Side::Unresolved => (!clubs.may_miss(self.transfer)).then_some(true),
        }
    }
}

/// The clubs of the save whose live squads show whoever joined them.
pub(super) struct SeenClubs<'a> {
    pub identity: Option<&'a dyn ClubIdentity>,
    /// Those whose do not.
    pub unseen: BTreeSet<u32>,
}

impl SeenClubs<'_> {
    pub(super) fn has(&self, club: u32) -> bool {
        !self.unseen.contains(&club)
    }

    /// Whether somebody may have gone to one of the others.
    fn may_miss(&self, transfer: &Transfer) -> bool {
        let names = [&*transfer.to_club, &*transfer.to_club_full_name];
        let id = transfer.to_club_id_fotmob;
        self.unseen.iter().any(|&club| {
            self.identity
                .is_none_or(|clubs| may_mean(clubs, names, id, club))
        })
    }
}

/// Everything reported about the clubs of the save.
pub struct Reports<'a>(Vec<Report<'a>>);

impl<'a> Reports<'a> {
    pub fn new(
        matcher: &dyn PlayerMatcher,
        identity: Option<&dyn ClubIdentity>,
        transfers: impl IntoIterator<Item = &'a Transfer>,
    ) -> Self {
        let reports = transfers.into_iter();
        Self(
            reports
                .filter_map(|transfer| Report::new(matcher, identity, transfer))
                .collect(),
        )
    }

    pub fn iter(&self) -> impl Iterator<Item = &Report<'a>> {
        self.0.iter()
    }

    /// The reports that tell who has left a club, and who is back `today`.
    /// `players`: FotMob player id → save player.
    pub(super) fn departures(
        &'a self,
        judge: Judge<'a>,
        players: &'a HashMap<i64, u32>,
        clubs: &SeenClubs<'_>,
        today: NaiveDate,
    ) -> Departures<'a> {
        let mut by_club: HashMap<u32, Movements<'a>> = HashMap::new();
        for report in &self.0 {
            let is_in_force = is_in_force(report.transfer, today);
            if let Side::Team(club) = report.to
                && is_in_force
            {
                by_club.entry(club).or_default().joined.push(report);
            }
            let Side::Team(club) = report.from else {
                continue;
            };
            let club = by_club.entry(club).or_default();
            if end(report.transfer, today).is_some() {
                club.returned.push(report);
            } else if is_in_force {
                match report.is_farewell(clubs) {
                    Some(true) => club.left.push(report),
                    Some(false) => {}
                    None => club.left_for_unseen.push(report),
                }
            }
        }
        Departures {
            judge,
            players,
            by_club,
        }
    }
}

/// What the reports say about a club.
#[derive(Default)]
struct Movements<'a> {
    left: Vec<&'a Report<'a>>,
    /// Those said to have gone to a club of the save whose squad is not known,
    /// or to one that may be of the save.
    left_for_unseen: Vec<&'a Report<'a>>,
    /// Who came, or came back.
    joined: Vec<&'a Report<'a>>,
    /// Loans that are over. Few sources know when one ends, so the others may
    /// still have him away.
    returned: Vec<&'a Report<'a>>,
}

/// Who has left the clubs of the save.
pub(super) struct Departures<'a> {
    judge: Judge<'a>,
    players: &'a HashMap<i64, u32>,
    by_club: HashMap<u32, Movements<'a>>,
}

impl<'a> Departures<'a> {
    /// The reports that `player`, one of the `roster`, left `club`; none if
    /// they may mean somebody else there.
    pub(super) fn of(&self, club: u32, player: u32, roster: &[u32]) -> Vec<&'a Transfer> {
        let about = self.about(club, |club| &club.left, player, roster);
        about.into_iter().map(|report| report.transfer).collect()
    }

    /// The club that `player` may have left `club` for, if that is one of the
    /// save and its squad is not known, or if it may be one of the save.
    pub(super) fn to_unseen(&self, club: u32, player: u32, roster: &[u32]) -> Option<String> {
        let about = self.about(club, |club| &club.left_for_unseen, player, roster);
        let report = about.first()?;
        let name = report.to.team();
        let name = name.map(|club| self.judge.matcher.team_name(club));
        let name = name.filter(|name| !name.is_empty());
        Some(name.unwrap_or(&report.transfer.to_club).to_owned())
    }

    /// Those of the reports that are about `player` and nobody else who is or
    /// was at the club, unless he has come back since.
    fn about(
        &self,
        club: u32,
        reports: impl for<'m> Fn(&'m Movements<'a>) -> &'m [&'a Report<'a>],
        player: u32,
        roster: &[u32],
    ) -> Vec<&'a Report<'a>> {
        let Some(club) = self.by_club.get(&club) else {
            return Vec::new();
        };
        let reports = reports(club).iter().copied();
        let mut about: Vec<&Report<'a>> = reports
            .filter(|report| self.is_about(report, player))
            .collect();
        let left = club.left.iter().chain(&club.left_for_unseen);
        let others: Vec<u32> = left
            .filter_map(|report| self.player_of(report))
            .chain(roster.iter().copied())
            .filter(|&other| other != player)
            .collect();
        let is_someone_else = about.iter().any(|report| {
            self.player_of(report).is_none()
                && others.iter().any(|&other| self.is_about(report, other))
        });
        if is_someone_else {
            return Vec::new();
        }
        let his = |reports: &[&'a Report<'a>]| -> Vec<&'a Report<'a>> {
            let his = reports.iter().filter(|other| self.is_about(other, player));
            his.copied().collect()
        };
        let joined = his(&club.joined).into_iter();
        let joined = joined.map(|report| report.date().unwrap_or(report.period().0));
        let lent = his(&club.returned).into_iter().filter_map(Report::date);
        let (joined, lent) = (joined.max(), lent.max());
        about.retain(|report| {
            let (first, last) = report.period();
            joined.is_none_or(|day| last >= day) && lent.is_none_or(|day| first > day)
        });
        about
    }

    /// The player a report is about, if FotMob's id tells.
    fn player_of(&self, report: &Report<'_>) -> Option<u32> {
        let id = positive(report.transfer.player_id_fotmob)?;
        self.players.get(&id).copied()
    }

    fn is_about(&self, report: &Report<'_>, player: u32) -> bool {
        match self.player_of(report) {
            Some(known) => known == player,
            None => self.judge.may_be_reported(&report.person, player),
        }
    }
}
