//! Captains, formations, tactics and pending-event reporting.

use std::collections::HashMap;

use chrono::NaiveDate;
use fl_sources::model::{CaptainUpdate, SquadSnapshot, TacticalUpdate, Transfer};

use super::support::*;
use crate::planning::{
    RosterMap, SaveClubs, pending_skipped, plan_captain_updates, plan_gameplan_formations,
    plan_gameplan_tactics, sort_skipped,
};

fn captain(club: &str, fotmob_team: i64, name: &str, fotmob_player: Option<i64>) -> CaptainUpdate {
    CaptainUpdate {
        club_name: club.to_owned(),
        team_id_fotmob: fotmob_team,
        player_name: name.to_owned(),
        player_id_fotmob: fotmob_player,
        age: 0,
        nationality: String::new(),
        source: String::new(),
        source_url: String::new(),
    }
}

fn tactic(fotmob_team: i64, settings: &[(&str, i32)]) -> TacticalUpdate {
    TacticalUpdate {
        club_name: format!("Team {fotmob_team}"),
        team_id_fotmob: fotmob_team,
        league_id: 0,
        settings: settings
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect(),
        sample_matches: 0,
        source_urls: Vec::new(),
    }
}

// py: test_captain_planner_requires_validated_club_and_roster_match
#[test]
fn captain_planner_requires_validated_club_and_roster_match() {
    let matcher = matcher(&[("Captain Player", 1002)], &[("Example FC", 101)]);

    let planned = plan_captain_updates(
        &[captain("Example FC", 42, "Captain Player", Some(987))],
        &matcher,
        &RosterMap::from([(101, vec![1002])]),
        &club_set(&[101]),
        &HashMap::from([(42, 101)]),
        80.0,
        &HashMap::new(),
    );

    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].team_id, 101);
    assert_eq!(planned[0].player_id, 1002);
    assert_eq!(planned[0].matched_player_name, "Captain Player");
}

/// The marker is from the last match. He may have left since.
#[test]
fn a_captain_the_club_no_longer_has_is_nobody() {
    let matcher = matcher(&[("Captain Player", 1002)], &[("Example FC", 101)]);
    let planned = plan_captain_updates(
        &[captain("Example FC", 42, "Captain Player", Some(987))],
        &matcher,
        &RosterMap::from([(101, vec![1003])]),
        &club_set(&[101]),
        &HashMap::from([(42, 101)]),
        80.0,
        &HashMap::new(),
    );
    assert_eq!(planned, []);
}

// py: test_captain_planner_prefers_resolved_fotmob_identity_over_name
#[test]
fn captain_planner_prefers_resolved_fotmob_identity_over_name() {
    let matcher = matcher(&[("Somebody Else", 1003), ("Captain Player", 1002)], &[]);

    let planned = plan_captain_updates(
        &[captain("Example FC", 42, "Capitão", Some(987))],
        &matcher,
        &RosterMap::from([(101, vec![1002, 1003])]),
        &club_set(&[101]),
        &HashMap::from([(42, 101)]),
        80.0,
        &HashMap::from([(987, 1002)]),
    );

    assert_eq!(
        planned
            .iter()
            .map(|item| (item.team_id, item.player_id))
            .collect::<Vec<_>>(),
        [(101, 1002)]
    );
}

#[test]
fn captain_planner_drops_a_club_with_conflicting_markers() {
    let matcher = matcher(&[], &[]);

    let planned = plan_captain_updates(
        &[
            captain("Example FC", 42, "First Captain", Some(987)),
            captain("Other FC", 43, "Other Captain", Some(990)),
            captain("Example FC", 42, "Second Captain", Some(988)),
        ],
        &matcher,
        &RosterMap::from([(101, vec![1001, 1002]), (102, vec![2001])]),
        &club_set(&[101, 102]),
        &HashMap::from([(42, 101), (43, 102)]),
        80.0,
        &HashMap::from([(987, 1001), (988, 1002), (990, 2001)]),
    );

    assert_eq!(
        planned
            .iter()
            .map(|item| (item.team_id, item.player_id))
            .collect::<Vec<_>>(),
        [(102, 2001)]
    );
}

#[test]
fn captain_planner_restarts_a_conflicted_club_on_a_third_marker() {
    let matcher = matcher(&[], &[]);

    let planned = plan_captain_updates(
        &[
            captain("Example FC", 42, "First Captain", Some(987)),
            captain("Other FC", 43, "Other Captain", Some(990)),
            captain("Example FC", 42, "Second Captain", Some(988)),
            captain("Example FC", 42, "Third Captain", Some(989)),
        ],
        &matcher,
        &RosterMap::from([(101, vec![1001, 1002, 1003]), (102, vec![2001])]),
        &club_set(&[101, 102]),
        &HashMap::from([(42, 101), (43, 102)]),
        80.0,
        &HashMap::from([(987, 1001), (988, 1002), (989, 1003), (990, 2001)]),
    );

    // The restarted club re-enters after the club that never conflicted.
    assert_eq!(
        planned
            .iter()
            .map(|item| (item.team_id, item.player_id))
            .collect::<Vec<_>>(),
        [(102, 2001), (101, 1003)]
    );
    assert_eq!(planned[1].source.player_name, "Third Captain");
}

// py: test_pending_provider_events_are_reported_with_reason_and_relevance
#[test]
fn pending_provider_events_are_reported_with_reason_and_relevance() {
    let identity = identity(&[(42, 101)], None);
    let club_ids = club_set(&[101]);
    let saves = SaveClubs {
        identity: &identity,
        club_ids: &club_ids,
    };
    let future = Transfer {
        date: "2026-12-01".to_owned(),
        to_club_id_fotmob: Some(42),
        player_id_fotmob: Some(555),
        ..transfer("Future Player", "Foreign Club", "Save Club")
    };
    let undated = transfer("Undated Player", "Foreign A", "Foreign B");

    let skipped = pending_skipped(
        &[future, undated],
        Some(&saves),
        NaiveDate::from_ymd_opt(2026, 10, 3).unwrap(),
    );

    assert_eq!(
        skipped
            .iter()
            .map(|item| {
                (
                    item.player_name.as_str(),
                    item.reason.as_str(),
                    item.relevant,
                    item.fotmob_player_id,
                )
            })
            .collect::<Vec<_>>(),
        [
            ("Future Player", "not_yet_effective", true, Some(555)),
            ("Undated Player", "undated_in_window", false, None),
        ]
    );
    // Only the date-pending event can resolve on its own.
    assert_eq!(
        skipped
            .iter()
            .map(|item| item.retryable)
            .collect::<Vec<_>>(),
        [true, false]
    );

    let mut reversed: Vec<_> = skipped.into_iter().rev().collect();
    sort_skipped(&mut reversed);
    assert_eq!(
        reversed
            .iter()
            .map(|item| item.player_name.as_str())
            .collect::<Vec<_>>(),
        ["Future Player", "Undated Player"]
    );
}

// py: test_gameplan_formations_require_supported_shapes_and_unambiguous_mapping
#[test]
fn gameplan_formations_require_supported_shapes_and_unambiguous_mapping() {
    let shape = |team_id: i64, formation: &str| SquadSnapshot {
        formation: Some(formation.to_owned()),
        ..snapshot(&format!("Team {team_id}"), team_id, Vec::new())
    };
    let snapshots = [
        shape(42, "04-2-03-1"),
        shape(44, "2-4-4"),
        shape(45, "4-3-3"),
        shape(46, "4-4-2"),
        shape(46, "4-2-3-1"),
    ];

    let planned = plan_gameplan_formations(
        &snapshots,
        &club_set(&[101, 103, 104]),
        &HashMap::from([(42, 101), (44, 103), (46, 104)]),
    );

    assert_eq!(planned, [(101, "4-2-3-1".to_owned())]);
}

#[test]
fn gameplan_tactics_fail_closed_on_conflicting_profiles_and_keep_order() {
    let updates = [
        // Unsorted input comes back sorted by setting name.
        tactic(43, &[("press", 3), ("line", 2)]),
        tactic(42, &[("press", 1)]),
        tactic(44, &[("line", 4)]),
        tactic(42, &[("press", 2)]),
        // Same profile again (any order) is not a conflict.
        tactic(43, &[("line", 2), ("press", 3)]),
        // A conflicted club stays dropped, even when the first profile returns.
        tactic(42, &[("press", 1)]),
        // Not a represented club / not bound / no settings.
        tactic(45, &[("line", 1)]),
        tactic(99, &[("line", 1)]),
        tactic(46, &[]),
    ];

    let planned = plan_gameplan_tactics(
        &updates,
        &club_set(&[101, 103, 104, 105]),
        &HashMap::from([(42, 101), (43, 103), (44, 104), (45, 999), (46, 105)]),
    );

    assert_eq!(
        planned,
        [
            (103, vec![("line".to_owned(), 2), ("press".to_owned(), 3)]),
            (104, vec![("line".to_owned(), 4)]),
        ]
    );
}
