//! Where a player ends up when news, live squads, the transfer log and the
//! save disagree, and that nobody else pays for it.

use std::collections::{BTreeMap, HashMap, HashSet};

use fl_sources::model::{ScrapeResult, SquadMember, Transfer, TransferType};

use super::support::*;
use crate::planning::{
    HistoryEntry, OverflowSelector, Plan, PlanInput, Resolution, RosterAction, Side, plan_transfers,
};

const MOVER: u32 = 5000;
const NOWHERE: u32 = 0;

/// The save clubs Alpha (10), Beta (20) and Gamma (30), whose live squads are
/// their rosters, and Mover Guy.
struct World {
    rosters: BTreeMap<u32, Vec<u32>>,
    /// Players missing from the live squad of their club.
    missing: HashSet<u32>,
    /// Clubs without a live squad.
    unlisted: HashSet<u32>,
    /// Clubs whose live squad has Mover Guy.
    listed_at: Vec<u32>,
    news: Vec<Transfer>,
    /// Shirt numbers from the live squads.
    shirts: Vec<Transfer>,
    log: Vec<HistoryEntry>,
    /// Names known to be no club of the save.
    outside: Vec<&'static str>,
    /// Names that cannot mean this club.
    never: Vec<(&'static str, u32)>,
}

fn club_name(club: u32) -> &'static str {
    match club {
        10 => "Alpha",
        20 => "Beta",
        30 => "Gamma",
        _ => "Free Agent",
    }
}

fn player_name(player: u32) -> String {
    if player == MOVER {
        "Mover Guy".to_owned()
    } else {
        format!("{} Player {player}", club_name(player / 100))
    }
}

impl World {
    /// The save has Mover Guy at `at`.
    fn new(at: u32) -> Self {
        let mut rosters: BTreeMap<u32, Vec<u32>> = [10, 20, 30]
            .into_iter()
            .map(|club| (club, ids(club * 100..club * 100 + 20)))
            .collect();
        if at != NOWHERE {
            rosters.get_mut(&at).unwrap().push(MOVER);
        }
        Self {
            rosters,
            missing: HashSet::new(),
            unlisted: HashSet::new(),
            listed_at: Vec::new(),
            news: Vec::new(),
            shirts: Vec::new(),
            log: Vec::new(),
            outside: Vec::new(),
            never: Vec::new(),
        }
    }

    fn listed_at(mut self, club: u32) -> Self {
        self.listed_at.push(club);
        self
    }

    /// The last piece of news is a deal that starts on `day`.
    fn starting(mut self, day: &str) -> Self {
        self.news.last_mut().unwrap().starts = day.to_owned();
        self
    }

    /// The last piece of news is a loan that ends on `day`.
    fn until(mut self, day: &str) -> Self {
        self.news.last_mut().unwrap().ends = day.to_owned();
        self
    }

    fn event(mut self, player: u32, from: u32, to: u32, date: &str, kind: TransferType) -> Self {
        let fotmob = |club: u32| (club != NOWHERE).then(|| 900 + i64::from(club));
        let event = Transfer {
            player_id_fotmob: Some(i64::from(player)),
            from_club_id_fotmob: fotmob(from),
            to_club_id_fotmob: fotmob(to),
            ..transfer(&player_name(player), club_name(from), club_name(to))
        };
        self.news.push(dated(event, date, kind));
        self
    }

    /// Mover Guy wears `number` at `club`.
    fn wearing(mut self, club: u32, number: u32) -> Self {
        self.shirts.push(Transfer {
            player_id_fotmob: Some(i64::from(MOVER)),
            to_club_id_fotmob: Some(900 + i64::from(club)),
            transfer_type: TransferType::ShirtNumberUpdate,
            shirt_number: Some(number),
            ..transfer(&player_name(MOVER), club_name(club), club_name(club))
        });
        self
    }

    /// Mover Guy is lent.
    fn loan(self, from: u32, to: u32, date: &str) -> Self {
        self.event(MOVER, from, to, date, TransferType::Loan)
    }

    /// Mover Guy is sold.
    fn sale(self, from: u32, to: u32, date: &str) -> Self {
        self.event(MOVER, from, to, date, TransferType::Transfer)
    }

    /// Fill the club up to `size` players.
    fn full(mut self, club: u32, size: usize) -> Self {
        let roster = self.rosters.get_mut(&club).unwrap();
        let missing = u32::try_from(size - roster.len()).unwrap();
        roster.extend(club * 100 + 20..club * 100 + 20 + missing);
        self
    }

    fn plan(&self) -> Plan {
        let everyone: Vec<u32> = self.rosters.values().flatten().copied().collect();
        let mut players: Vec<(String, u32)> = everyone
            .iter()
            .copied()
            .filter(|&player| player != MOVER)
            .map(|player| (player_name(player), player))
            .collect();
        players.push((player_name(MOVER), MOVER));
        let matcher = matcher_owned(
            &players,
            HashMap::new(),
            &[("Alpha", 10), ("Beta", 20), ("Gamma", 30)],
        );
        let mut club_identity = identity(&[(910, 10), (920, 20), (930, 30)], Some(&matcher));
        let outside = self.outside.iter();
        club_identity
            .names
            .extend(outside.map(|name| ((*name).to_owned(), Resolution::Outside)));
        let never = self.never.iter();
        club_identity.never = never.map(|&(name, club)| (name.to_owned(), club)).collect();
        let listed = |club: &u32| !self.unlisted.contains(club);
        let squads = self.rosters.iter().filter(|(club, _)| listed(club));
        let squads = squads.map(|(&club, roster)| {
            let mut members: Vec<SquadMember> = roster
                .iter()
                .filter(|player| **player != MOVER && !self.missing.contains(player))
                .map(|&player| member(&player_name(player), Some(i64::from(player))))
                .collect();
            if self.listed_at.contains(&club) {
                members.push(member(&player_name(MOVER), Some(i64::from(MOVER))));
            }
            let strangers = 0..11_i64.saturating_sub(i64::try_from(members.len()).unwrap());
            members.extend(strangers.map(|at| member(&format!("Stranger {at}"), Some(9000 + at))));
            snapshot(club_name(club), 900 + i64::from(club), members)
        });
        let rosters: Vec<_> = self
            .rosters
            .iter()
            .map(|(&club, roster)| team(club, roster))
            .collect();
        plan_transfers(&PlanInput {
            scrape: &ScrapeResult {
                transfers: self.news.clone(),
                roster_updates: self.shirts.clone(),
                squad_snapshots: squads.collect(),
                ..ScrapeResult::default()
            },
            matcher: &matcher,
            club_identity: Some(&club_identity),
            threshold: 80.0,
            rosters: &rosters,
            club_ids: &club_set(&[10, 20, 30]),
            history: &self.log,
            player_names: &players.into_iter().map(|(name, id)| (id, name)).collect(),
            overflow: &LastUnprotected,
            allow_overflow_release: true,
            today: chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap(),
            squad_moves: true,
        })
    }
}

/// Drops the last player of a full roster whom nobody protects.
struct LastUnprotected;

impl OverflowSelector for LastUnprotected {
    fn find_candidate(
        &self,
        _: u32,
        incoming: u32,
        roster: &[u32],
        protected: &HashSet<u32>,
    ) -> Option<u32> {
        let free = |id: &u32| *id != 0 && *id != incoming && !protected.contains(id);
        roster.iter().copied().rfind(free)
    }
}

/// What the plan changes: `(player, from, to, dropped to make room)`.
fn changes(plan: &Plan) -> Vec<(u32, u32, u32, Option<u32>)> {
    plan.roster_actions
        .iter()
        .filter(|step| !matches!(step.action, RosterAction::Noop | RosterAction::Skip))
        .map(|step| {
            let to = match step.matched.to {
                Side::Team(team) => team,
                _ => NOWHERE,
            };
            (
                step.matched.player_id.unwrap(),
                step.current_team_id.unwrap_or(NOWHERE),
                to,
                step.overflow_player_id,
            )
        })
        .collect()
}

/// Reasons of everything the plan leaves out.
fn reasons(plan: &Plan) -> Vec<&str> {
    plan.skipped.iter().map(|row| row.reason.as_str()).collect()
}

/// A change of Mover Guy in the transfer log.
fn logged(from: u32, to: u32, date: &str) -> HistoryEntry {
    let team = |club| (club != NOWHERE).then_some(club);
    HistoryEntry {
        player_id: Some(MOVER),
        fotmob_player_id: Some(i64::from(MOVER)),
        from_team_id: team(from),
        to_team_id: team(to),
        transfer_type: "transfer".to_owned(),
        transfer_date: date.to_owned(),
        ..HistoryEntry::default()
    }
}

#[test]
fn a_loan_that_is_over_does_not_move_a_player_who_is_back() {
    // FotMob leaves out most returns: nothing says when he came back.
    let plan = World::new(10)
        .listed_at(10)
        .loan(10, 20, "2026-01-07")
        .plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), [""; 0]);
    // Nor does anything have to bring him back.
    assert_eq!(plan.roster_actions.len(), 1);

    // While he is there, the loan counts.
    let plan = World::new(10)
        .listed_at(20)
        .loan(10, 20, "2026-01-07")
        .plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 20, None)]);
}

#[test]
fn a_player_goes_straight_to_the_club_that_has_him() {
    let plan = World::new(10)
        .listed_at(30)
        .loan(10, 20, "2026-01-07")
        .sale(10, 30, "2026-07-10")
        .plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 30, None)]);
    let sale = plan
        .roster_actions
        .iter()
        .find(|step| step.action == RosterAction::Move)
        .unwrap();
    assert_eq!(sale.matched.transfer.date, "2026-07-10");
    assert_eq!(sale.matched.transfer.transfer_type, TransferType::Transfer);

    // Without a word on how he came there, his squad is enough.
    let plan = World::new(10)
        .listed_at(30)
        .loan(10, 20, "2026-01-07")
        .plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 30, None)]);
}

#[test]
fn of_two_spells_at_a_club_the_last_one_counts() {
    let plan = World::new(10)
        .listed_at(20)
        .loan(10, 20, "2026-01-07")
        .sale(20, 30, "2026-06-20")
        .sale(30, 20, "2026-08-30")
        .plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 20, None)]);
    let step = &plan.roster_actions[2];
    assert_eq!(
        (step.action, step.matched.transfer.date.as_str()),
        (RosterAction::Move, "2026-08-30")
    );
}

#[test]
fn without_one_live_squad_the_events_decide() {
    // In two squads.
    let loan = World::new(10).loan(10, 20, "2026-01-07");
    let mut listed_twice = loan.listed_at(10).listed_at(20);
    for _ in 0..20 {
        // Whichever squad comes first.
        assert_eq!(changes(&listed_twice.plan()), [(MOVER, 10, 20, None)]);
    }
    // In none, as far as anybody knows.
    listed_twice.listed_at.clear();
    listed_twice.unlisted = [20].into();
    assert_eq!(changes(&listed_twice.plan()), [(MOVER, 10, 20, None)]);
}

#[test]
fn a_player_who_is_where_he_belongs_still_gets_his_number() {
    let plan = World::new(10).listed_at(10).wearing(10, 7).plan();
    let step = &plan.roster_actions[0];
    assert_eq!(step.action, RosterAction::ShirtUpdate);
    assert_eq!(changes(&plan), [(MOVER, 10, 10, None)]);
}

#[test]
fn a_new_signing_stays_for_a_month_without_being_listed() {
    let signed = |date: &str| World::new(10).sale(10, 20, date);
    assert_eq!(
        changes(&signed("2026-11-25").plan()),
        [(MOVER, 10, 20, None)]
    );
    // After that he has left the new club as well. He does not even go there.
    let plan = signed("2026-11-24").plan();
    assert_eq!(changes(&plan), [(MOVER, 10, NOWHERE, None)]);
    assert_eq!(reasons(&plan), [""; 0]);

    // The same once he is there, whether the news or only the log tells.
    let there = |date: &str| {
        let mut world = World::new(20);
        world.log = vec![logged(10, 20, date)];
        world
    };
    for world in [
        there("2026-11-25"),
        there("2026-11-25").sale(10, 20, "2026-11-25"),
    ] {
        assert_eq!(changes(&world.plan()), []);
    }
    for world in [
        there("2026-11-24"),
        there("2026-11-24").sale(10, 20, "2026-11-24"),
    ] {
        assert_eq!(changes(&world.plan()), [(MOVER, 20, NOWHERE, None)]);
    }
}

#[test]
fn who_has_left_again_is_not_signed_and_costs_nobody_his_place() {
    // A free agent in the save.
    let plan = World::new(NOWHERE).sale(NOWHERE, 20, "2026-02-03").plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), [""; 0]);
    assert_eq!(plan.roster_actions.len(), 1, "there is nobody to release");

    // Beta is full.
    let world = World::new(10).full(20, 40).sale(10, 20, "2026-02-03");
    assert_eq!(changes(&world.plan()), [(MOVER, 10, NOWHERE, None)]);
}

#[test]
fn a_deal_waits_until_it_starts() {
    let deal = || {
        World::new(10)
            .sale(10, 20, "2026-12-10")
            .starting("2027-01-01")
    };
    let plan = deal().listed_at(10).plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["not_yet_effective"]);
    let row = &plan.skipped[0];
    assert_eq!(row.detail, "Starts 2027-01-01; applied then");
    assert!(row.retryable && row.relevant);
    // Nobody knows where he is.
    let mut unknown = deal();
    unknown.unlisted = [10].into();
    let plan = unknown.plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["not_yet_effective"]);

    // His new club has him already, or the old one has let him go.
    for world in [deal().listed_at(20), deal()] {
        let plan = world.plan();
        assert_eq!(changes(&plan), [(MOVER, 10, 20, None)]);
        assert_eq!(reasons(&plan), [""; 0]);
    }

    // It has started.
    let started = World::new(10)
        .sale(10, 20, "2026-10-10")
        .starting("2026-12-20");
    assert_eq!(changes(&started.plan()), [(MOVER, 10, 20, None)]);
}

#[test]
fn a_loan_counts_until_it_ends() {
    let loan = |end: &str| {
        let mut world = World::new(10).loan(10, 20, "2026-02-01").until(end);
        world.unlisted = [10, 20].into();
        world
    };
    let lent = [(MOVER, 10, 20, None)];
    assert_eq!(changes(&loan("2026-12-25").plan()), lent);
    let plan = loan("2026-12-24").plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["loan_over"]);
    let row = &plan.skipped[0];
    assert_eq!(row.detail, "The loan ended on 2026-12-24");
    assert!(!row.retryable);

    // He stayed there.
    let mut stayed = loan("2026-06-30").listed_at(20);
    stayed.unlisted = [10].into();
    assert_eq!(changes(&stayed.plan()), lent);
    // His own club sold him afterwards.
    let sold = loan("2026-06-30").sale(10, 30, "2026-12-20");
    assert_eq!(changes(&sold.plan()), [(MOVER, 10, 30, None)]);
    // Beta called him back from Alpha, and lent him to Gamma once more.
    let called_back = loan("2026-06-30")
        .loan(20, 30, "2025-08-20")
        .loan(20, 30, "2026-12-20");
    assert_eq!(
        changes(&called_back.plan()),
        [(MOVER, 10, 20, None), (MOVER, 20, 30, None)]
    );
    // What Beta did with him before says nothing.
    let bought_before = loan("2026-06-30").sale(20, 10, "2026-01-20");
    assert_eq!(changes(&bought_before.plan()), []);
}

/// He is missing from his club's live squad, but it is known when he leaves.
#[test]
fn a_release_that_is_still_to_come_is_not_made_early() {
    let mut world = World::new(10)
        .listed_at(30)
        .sale(10, NOWHERE, "2026-12-10")
        .starting("2027-01-01");
    // This may be the squad of another club than Gamma.
    world.missing = (3004..3020).collect();
    let plan = world.plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(
        reasons(&plan),
        ["snapshot_coverage_low", "not_yet_effective"]
    );
}

/// Nobody can tell whether Alpha has him back.
#[test]
fn whoever_left_his_new_club_too_stays_if_the_old_one_was_not_seen() {
    let sold = || World::new(10).sale(10, 20, "2026-09-01");
    assert_eq!(changes(&sold().plan()), [(MOVER, 10, NOWHERE, None)]);
    let mut unseen = sold();
    unseen.unlisted = [10].into();
    let plan = unseen.plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["new_club_unconfirmed"]);
    let row = &plan.skipped[0];
    assert_eq!(
        (row.player_name.as_str(), row.from_team.as_str()),
        ("Mover Guy", "Alpha")
    );
    assert!(row.detail.contains("joined Beta"), "{}", row.detail);
}

#[test]
fn a_loan_abroad_that_has_ended_is_no_departure() {
    let lent = || {
        World::new(10)
            .loan(10, NOWHERE, "2026-02-01")
            .until("2026-06-30")
    };
    let mut unknown = lent();
    unknown.unlisted = [10].into();
    assert_eq!(changes(&unknown.plan()), []);
    // His club does without him all the same.
    let gone = lent().plan();
    assert_eq!(changes(&gone), [(MOVER, 10, NOWHERE, None)]);
    let release = gone
        .roster_actions
        .iter()
        .find(|step| step.action == RosterAction::Release)
        .unwrap();
    assert_eq!(
        release.matched.transfer.transfer_type,
        TransferType::SquadRelease
    );
}

#[test]
fn nobody_is_released_from_the_club_he_is_about_to_join() {
    let mut world = World::new(20)
        .sale(10, 20, "2026-10-10")
        .starting("2027-01-01");
    world.unlisted = [10].into();
    let plan = world.plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), [""; 0]);
}

#[test]
fn a_deal_that_waits_does_not_hide_what_happens_before_it() {
    // His loan at Alpha ends, and he joins Gamma next year.
    let world = World::new(10)
        .sale(20, 30, "2026-11-01")
        .starting("2027-01-01")
        .event(MOVER, 10, 20, "2026-12-20", TransferType::EndOfLoan)
        .listed_at(20);
    let plan = world.plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 20, None)]);
    assert_eq!(reasons(&plan), ["not_yet_effective"]);
}

#[test]
fn fresh_news_that_the_live_squads_contradict_is_told() {
    let world = |date: &str| World::new(10).listed_at(10).sale(10, 20, date);
    let plan = world("2026-12-20").plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["still_in_squad"]);
    // Only the latest news, and only while it is fresh.
    let back = world("2026-12-01").sale(20, 10, "2026-12-20");
    assert_eq!(reasons(&back.plan()), [""; 0]);
    assert_eq!(reasons(&world("2026-11-01").plan()), [""; 0]);
}

#[test]
fn a_move_that_was_made_before_is_made_again_if_he_is_needed_there() {
    let mut world = World::new(10).loan(10, 20, "2026-12-20");
    world.log = vec![logged(10, 20, "2026-12-20")];
    // He has moved on since, says the log.
    assert_eq!(changes(&world.plan()), []);
    // The live squad of his club knows better.
    let world = world.listed_at(20);
    assert_eq!(changes(&world.plan()), [(MOVER, 10, 20, None)]);
}

#[test]
fn an_unclear_event_of_a_player_who_is_where_he_belongs_is_no_problem() {
    let unclear = |world: World| {
        let mut world = world.loan(10, 20, "2026-01-07");
        world.news[0].to_club = "Beto".to_owned();
        world.news[0].to_club_id_fotmob = None;
        world
    };
    let plan = unclear(World::new(10)).plan();
    assert_eq!(reasons(&plan), ["destination_team_not_matched"]);
    let plan = unclear(World::new(10).listed_at(10)).plan();
    assert_eq!(reasons(&plan), [""; 0]);
}

/// `Sporting` may be one of several clubs, but Pedro Gonçalves is at only one
/// of them.
#[test]
fn a_club_of_unclear_name_that_somebody_leaves_is_the_one_he_is_at() {
    let from = |name: &str, at: u32| {
        let mut world = World::new(at).sale(10, 20, "2026-12-07");
        name.clone_into(&mut world.news[0].from_club);
        world.news[0].from_club_id_fotmob = None;
        world.never = vec![("Gamme", 10), ("Alphe", 30)];
        world
    };
    let plan = from("Alphe", 10).plan();
    assert_eq!(changes(&plan), [(MOVER, 10, 20, None)]);
    assert_eq!(reasons(&plan), [""; 0]);
    for (name, at) in [("Gamme", 10), ("Alphe", 30)] {
        let plan = from(name, at).plan();
        assert_eq!(reasons(&plan), ["source_team_not_matched"], "{name}");
        let released = [(MOVER, at, NOWHERE, None)];
        assert_eq!(
            changes(&plan),
            released,
            "{name}: his club does not list him"
        );
    }
    // Of the way to where he is already, nothing is left to do.
    let plan = from("Alphe", 20).plan();
    assert_eq!(changes(&plan), []);
    assert_eq!(reasons(&plan), ["source_team_not_matched"]);

    // Several may have a similar name.
    let mut world = from("Alphe", 10);
    world.news[0].player_name = "Mover Gui".to_owned();
    assert_eq!(reasons(&world.plan()), ["player_not_matched"]);
}

#[test]
fn whoever_left_for_a_club_of_unclear_name_is_gone_unless_that_may_be_an_unseen_one() {
    let mut world = World::new(10).sale(10, 20, "2026-07-07");
    world.news[0].to_club = "Beto".to_owned();
    world.news[0].to_club_id_fotmob = None;
    let released = [(MOVER, 10, NOWHERE, None)];
    assert_eq!(changes(&world.plan()), released);

    // Beta's squad would show him.
    world.unlisted.insert(20);
    let plan = world.plan();
    assert_eq!(changes(&plan), []);
    let unclear = "destination_team_not_matched";
    assert_eq!(reasons(&plan), ["new_club_unconfirmed", unclear]);
}

#[test]
fn nobody_leaves_his_club_for_its_second_team() {
    let to = |club: &'static str| {
        let mut world = World::new(10).loan(10, NOWHERE, "2026-12-20");
        world.news[0].to_club = club.to_owned();
        world.outside.push(club);
        // Its live squad would tell that he is not in the first team.
        world.unlisted.insert(10);
        world.plan()
    };
    for club in ["Omega", "Omega II", "Alpha Rovers"] {
        let released = [(MOVER, 10, NOWHERE, None)];
        assert_eq!(changes(&to(club)), released, "{club}");
    }
    for club in ["Alpha II", "Alpha Futures", "Jong Alpha"] {
        let plan = to(club);
        assert_eq!(changes(&plan), [], "{club}");
        assert_eq!(reasons(&plan), ["own_second_team"], "{club}");
    }
}

#[test]
fn an_outdated_roster_does_not_keep_anybody_out() {
    // Of Gamma's 20 players only 5 are still there.
    let mut world = World::new(10).listed_at(30).event(
        MOVER,
        10,
        NOWHERE,
        "2026-06-28",
        TransferType::FreeTransfer,
    );
    world.missing = (3005..3020).collect();
    assert_eq!(changes(&world.plan()), [(MOVER, 10, 30, None)]);

    // With 4 it may be the squad of another club. What the news says about
    // him counts, and Gamma gets him only once he has no club.
    world.missing.insert(3004);
    assert_eq!(
        changes(&world.plan()),
        [(MOVER, 10, NOWHERE, None), (MOVER, NOWHERE, 30, None)]
    );

    // Without news, Alpha's own squad tells that he has left.
    let mut world = World::new(10).listed_at(30);
    world.missing = (3004..3020).collect();
    let released = [(MOVER, 10, NOWHERE, None)];
    assert_eq!(changes(&world.plan()), released);
    assert_eq!(reasons(&world.plan()), ["snapshot_coverage_low"]);

    // 4 are too few for a small roster as well.
    world.rosters.get_mut(&30).unwrap().truncate(8);
    assert_eq!(changes(&world.plan()), released);
    assert_eq!(reasons(&world.plan()), ["snapshot_coverage_low"]);
}

#[test]
fn whoever_comes_to_a_full_club_waits_until_others_have_left() {
    // Beta's live squad has everybody but the last two.
    let mut world = World::new(10)
        .listed_at(20)
        .full(20, 40)
        .loan(10, 20, "2026-01-07");
    world.missing = [2038, 2039].into();
    assert_eq!(
        changes(&world.plan()),
        [
            (2038, 20, NOWHERE, None),
            (2039, 20, NOWHERE, None),
            (MOVER, 10, 20, None),
        ]
    );
}

#[test]
fn what_happens_to_one_player_keeps_its_order_while_he_waits() {
    // Beta is full until one of its players leaves it.
    let mut world = World::new(10)
        .full(20, 40)
        .sale(10, 20, "2026-07-01")
        .sale(20, 30, "2026-07-05")
        .event(2000, 20, 10, "2026-07-10", TransferType::Transfer);
    world.unlisted = [10, 20, 30].into();
    assert_eq!(
        changes(&world.plan()),
        [
            (2000, 20, 10, None),
            (MOVER, 10, 20, None),
            (MOVER, 20, 30, None),
        ]
    );
}

#[test]
fn a_full_club_that_nobody_leaves_drops_one_player_for_each_arrival() {
    let mut world = World::new(10).full(20, 40).loan(10, 20, "2026-01-07");
    world.unlisted = [20].into();
    assert_eq!(changes(&world.plan()), [(MOVER, 10, 20, Some(2039))]);

    // Two full clubs swap players: the first makes room for the second.
    let mut world = World::new(10)
        .full(10, 40)
        .full(20, 40)
        .sale(10, 20, "2026-07-01")
        .event(2000, 20, 10, "2026-07-02", TransferType::Transfer);
    world.unlisted = [10, 20].into();
    assert_eq!(
        changes(&world.plan()),
        [(MOVER, 10, 20, Some(2039)), (2000, 20, 10, None)]
    );
}
