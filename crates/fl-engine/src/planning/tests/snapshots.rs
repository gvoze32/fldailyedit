//! Scenarios for moves and releases derived from live squads.

use std::collections::{HashMap, HashSet};

use fl_sources::model::{
    ScrapeResult, SquadMember, SquadSnapshot, Transfer, TransferType, UnreadClub,
};

use super::support::*;
use crate::matcher::PlayerAttrs;
use crate::planning::{
    HistoryEntry, MatchedTransfer, OverflowSelector, Plan, PlanInput, RosterAction, ShirtNumbers,
    Side, plan_transfers,
};

/// `(f"{prefix} {id}", id)` catalog entries.
fn named(prefix: &str, ids: impl IntoIterator<Item = u32>) -> Vec<(String, u32)> {
    ids.into_iter()
        .map(|id| (format!("{prefix} {id}"), id))
        .collect()
}

/// `{id: f"{prefix} {id}"}` display names.
fn labels(prefix: &str, ids: impl IntoIterator<Item = u32>) -> HashMap<u32, String> {
    named(prefix, ids)
        .into_iter()
        .map(|(name, id)| (id, name))
        .collect()
}

/// Squad members `f"{prefix} {id}"` with FotMob id `fotmob(index)`, `index`
/// counting from zero.
fn squad(
    prefix: &str,
    ids: impl IntoIterator<Item = u32>,
    fotmob: impl Fn(usize) -> i64,
) -> Vec<SquadMember> {
    ids.into_iter()
        .enumerate()
        .map(|(index, id)| member(&format!("{prefix} {id}"), Some(fotmob(index))))
        .collect()
}

fn attrs(position: &str, age: u32) -> PlayerAttrs {
    PlayerAttrs {
        position: position.to_owned(),
        age,
        ..PlayerAttrs::default()
    }
}

fn roster(ids: impl IntoIterator<Item = u32>) -> Vec<u32> {
    ids.into_iter().collect()
}

fn rows(matched: &[MatchedTransfer]) -> Vec<(TransferType, Option<u32>, Side, Side)> {
    matched
        .iter()
        .map(|item| {
            (
                item.transfer.transfer_type,
                item.player_id,
                item.from,
                item.to,
            )
        })
        .collect()
}

fn kinds(matched: &[MatchedTransfer]) -> Vec<(Option<u32>, TransferType)> {
    matched
        .iter()
        .map(|item| (item.player_id, item.transfer.transfer_type))
        .collect()
}

fn shirt_update(
    name: &str,
    club: &str,
    number: u32,
    fotmob_team: i64,
    fotmob_player: i64,
) -> Transfer {
    Transfer {
        transfer_type: TransferType::ShirtNumberUpdate,
        shirt_number: Some(number),
        from_club_id_fotmob: Some(fotmob_team),
        to_club_id_fotmob: Some(fotmob_team),
        player_id_fotmob: Some(fotmob_player),
        ..transfer(name, club, club)
    }
}

// py: test_stateful_matching_uses_snapshot_identity_map_for_current_move
#[test]
fn stateful_matching_uses_snapshot_identity_map_for_current_move() {
    let mut players = vec![("Anderson Lopes".to_owned(), 3001)];
    players.extend(named("Source Player", 3002..3019));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Old Club", 10), ("Vissel Kobe", 20)],
    );
    let source_snapshot = snapshot(
        "Old Club",
        777,
        squad("Source Player", 3002..3013, |index| {
            6000 + 3002 + index as i64
        }),
    );
    let mut destination_members = vec![member("Anderson Lopes", Some(498456))];
    destination_members
        .extend((0..10).map(|index| member(&format!("Snapshot Player {index}"), None)));
    let destination_snapshot = snapshot("Vissel Kobe", 4688, destination_members);

    let club_identity = identity(&[(4688, 20), (777, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, roster(3001..3019)), (20, Vec::new())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![source_snapshot, destination_snapshot];
    let matched = run.run().matched;

    assert_eq!(matched.len(), 1);
    assert_eq!(
        matched[0].transfer.transfer_type,
        TransferType::SquadRegistration
    );
    assert_eq!(matched[0].player_id, Some(3001));
    assert_eq!(matched[0].from, Side::Team(10));
    assert_eq!(matched[0].to, Side::Team(20));
}

// py: test_fast_snapshot_move_allows_uncovered_source_and_shirt_identity
// Deep behavior only: the source club is also covered by a complete snapshot
// (the fast `allow_uncovered_source` mode is not ported).
#[test]
fn fast_snapshot_move_allows_uncovered_source_and_shirt_identity() {
    let source_ids = roster(3001..3019);
    let destination_ids = roster(4001..4017);
    let mut players = vec![("Current Player".to_owned(), 3001)];
    players.extend(named("Source Player", source_ids[1..].iter().copied()));
    players.extend(named("Destination Player", destination_ids.iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Source FC", 10), ("Destination FC", 20)],
    );
    let source_snapshot = snapshot(
        "Source FC",
        100,
        squad("Source Player", source_ids[1..].iter().copied(), |index| {
            7001 + index as i64
        }),
    );
    let mut destination_members = vec![SquadMember {
        shirt_number: Some(7),
        ..member("Current Player", Some(9001))
    }];
    destination_members.extend(squad(
        "Destination Player",
        destination_ids.iter().copied(),
        |index| 9002 + index as i64,
    ));
    let destination_snapshot = snapshot("Destination FC", 200, destination_members);

    let club_identity = identity(&[(200, 20), (100, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, source_ids.clone()), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.transfers = vec![shirt_update(
        "Current Player",
        "Destination FC",
        7,
        200,
        9001,
    )];
    run.identity = Some(&club_identity);
    run.snapshots = vec![source_snapshot, destination_snapshot];
    let matched = run.run().matched;

    let found: Vec<_> = matched
        .iter()
        .map(|item| {
            (
                item.transfer.transfer_type,
                item.player_id,
                item.from,
                item.to,
                item.transfer.shirt_number,
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (
                TransferType::SquadRegistration,
                Some(3001),
                Side::Team(10),
                Side::Team(20),
                Some(7)
            ),
            (
                TransferType::ShirtNumberUpdate,
                Some(3001),
                Side::Team(20),
                Side::Team(20),
                Some(7)
            ),
        ]
    );
}

// py: test_current_squad_registers_catalog_player_missing_from_local_roster
#[test]
fn current_squad_registers_catalog_player_missing_from_local_roster() {
    let existing_ids = roster(3001..3026);
    let mut players = vec![("Missing Catalog Player".to_owned(), 3999)];
    players.extend(named("Destination Player", existing_ids.iter().copied()));
    let matcher = matcher_owned(&players, HashMap::new(), &[("Destination FC", 20)]);
    let mut members = vec![member("Missing Catalog Player", Some(9001))];
    members.extend(squad(
        "Destination Player",
        existing_ids.iter().copied(),
        |index| 9002 + index as i64,
    ));
    let destination = snapshot("Destination FC", 200, members);

    let club_identity = identity(&[(200, 20)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(20, existing_ids.clone())], &[20]);
    run.identity = Some(&club_identity);
    run.snapshots = vec![destination];
    let matched = run.run().matched;

    assert_eq!(
        rows(&matched),
        vec![(
            TransferType::SquadRegistration,
            Some(3999),
            Side::Outside,
            Side::Team(20)
        )]
    );
    let output = plan(
        &matched,
        &[team(20, &existing_ids)],
        &club_set(&[20]),
        &NoOverflow,
        &[],
        true,
        &HashMap::new(),
    );
    assert_eq!(actions(&output), vec![("add", None)]);
}

// py: test_current_squad_registers_catalog_player_with_stale_roster_extras
#[test]
fn current_squad_registers_catalog_player_with_stale_roster_extras() {
    let existing_ids = roster(3001..3026);
    let stale_ids = roster(5001..5011);
    let mut players = vec![("Missing Catalog Player".to_owned(), 3999)];
    players.extend(named("Destination Player", existing_ids.iter().copied()));
    players.extend(named("Stale Academy Player", stale_ids.iter().copied()));
    let matcher = matcher_owned(&players, HashMap::new(), &[("Destination FC", 20)]);
    let mut members = vec![member("Missing Catalog Player", Some(9001))];
    members.extend(squad(
        "Destination Player",
        existing_ids.iter().copied(),
        |index| 9002 + index as i64,
    ));
    let destination = snapshot("Destination FC", 200, members);

    let club_identity = identity(&[(200, 20)], Some(&matcher));
    let local: Vec<u32> = existing_ids.iter().chain(&stale_ids).copied().collect();
    let mut run = MatchRun::new(&matcher, vec![(20, local)], &[20]);
    run.identity = Some(&club_identity);
    run.snapshots = vec![destination];
    let matched = run.run().matched;

    assert_eq!(
        rows(&matched),
        vec![(
            TransferType::SquadRegistration,
            Some(3999),
            Side::Outside,
            Side::Team(20)
        )]
    );
}

// py: test_current_squad_moves_from_uncovered_source_with_healthy_destination
#[test]
fn current_squad_moves_from_uncovered_source_with_healthy_destination() {
    let source_player_id = 3001;
    let destination_ids = roster(4001..4017);
    let mut players = vec![("Current Player".to_owned(), source_player_id)];
    players.extend(named("Destination Player", destination_ids.iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Source FC", 10), ("Destination FC", 20)],
    );
    let mut members = vec![member("Current Player", Some(9001))];
    members.extend(squad(
        "Destination Player",
        destination_ids.iter().copied(),
        |index| 9002 + index as i64,
    ));
    let destination = snapshot("Destination FC", 200, members);

    let club_identity = identity(&[(200, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, vec![source_player_id]), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![destination];
    let matched = run.run().matched;

    assert_eq!(
        rows(&matched),
        vec![(
            TransferType::SquadRegistration,
            Some(source_player_id),
            Side::Team(10),
            Side::Team(20)
        )]
    );
}

// py: test_snapshot_identity_collision_keeps_current_roster_anchor
#[test]
fn snapshot_identity_collision_keeps_current_roster_anchor() {
    let source_ids = roster(3001..3018);
    let destination_ids = roster(4001..4017);
    let mut players = vec![("Allan".to_owned(), 3001)];
    players.extend(named("Source Player", source_ids[1..].iter().copied()));
    players.extend(named("Destination Player", destination_ids.iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Lanus", 10), ("Manchester City", 20)],
    );
    let mut source_members = vec![member("Allan", Some(9000))];
    source_members.extend(squad(
        "Source Player",
        source_ids[1..].iter().copied(),
        |index| 9101 + index as i64,
    ));
    let mut destination_members = vec![member("Allan", Some(9001))];
    destination_members.extend(squad(
        "Destination Player",
        destination_ids.iter().copied(),
        |index| 9201 + index as i64,
    ));

    let club_identity = identity(&[(100, 10), (200, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, source_ids.clone()), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![
        snapshot("Lanus", 100, source_members),
        snapshot("Manchester City", 200, destination_members),
    ];
    let matched = run.run().matched;

    assert!(matched.is_empty(), "unexpected matches: {matched:?}");
}

// py: test_snapshot_prefers_club_roster_over_unrelated_exact_name
#[test]
fn snapshot_prefers_club_roster_over_unrelated_exact_name() {
    let current_ids = roster(4001..4018);
    let mut players = vec![
        ("Endrick Felipe".to_owned(), 4001),
        ("Endrick".to_owned(), 5001),
    ];
    players.extend(named("Player", current_ids[1..].iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Real Madrid", 10), ("Malaysia", 20)],
    );
    let mut members = vec![member("Endrick", Some(9001))];
    members.extend(squad("Player", current_ids[1..].iter().copied(), |index| {
        9002 + index as i64
    }));

    let club_identity = identity(&[(8633, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, current_ids.clone()), (20, vec![5001])],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Real Madrid", 8633, members)];
    let matched = run.run().matched;

    assert!(matched.is_empty(), "unexpected matches: {matched:?}");
}

// py: test_snapshot_short_name_prefers_local_long_identity_over_catalog_name
#[test]
fn snapshot_short_name_prefers_local_long_identity_over_catalog_name() {
    let matcher = matcher_with_attrs(
        &[("Gabriel", 90866), ("Gabriel Magalhães", 111207)],
        HashMap::from([(111207, attrs("CB", 28))]),
        &[("Arsenal", 10), ("Other", 20)],
    );
    let candidate = SquadMember {
        position: "CB".to_owned(),
        age: 28,
        ..member("Gabriel", None)
    };
    let club_identity = identity(&[(9825, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, vec![111207]), (20, Vec::new())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Arsenal", 9825, vec![candidate])];

    let live = run.run().report.live_squad_ids;

    assert_eq!(live[&10], HashSet::from([111207]));
}

// py: test_snapshot_global_fuzzy_rejects_unsafe_near_name
#[test]
fn snapshot_global_fuzzy_rejects_unsafe_near_name() {
    let matcher = matcher(
        &[("Peque Fernández", 131798), ("Ezequiel Fernández", 140305)],
        &[("Al Qadsiah", 10), ("Other", 20)],
    );
    let candidate = SquadMember {
        position: "CDM".to_owned(),
        age: 24,
        ..member("Equi Fernández", None)
    };
    let club_identity = identity(&[(101918, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, Vec::new()), (20, vec![131798])],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Al Qadsiah", 101918, vec![candidate])];

    let live = run.run().report.live_squad_ids;

    assert_eq!(live[&10], HashSet::new());
}

// The reference moved nobody either.
// py: test_unhealthy_snapshot_skips_inferred_moves_and_releases
#[test]
fn an_outdated_roster_releases_nobody_but_takes_whom_the_live_squad_has() {
    let source_ids = roster(5001..5039);
    let destination_ids = roster(6001..6017);
    let mut players = vec![("Move Me".to_owned(), 5001)];
    players.extend(named("Source Player", source_ids[1..].iter().copied()));
    players.extend(named("Destination Player", destination_ids.iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Source FC", 10), ("Destination FC", 20)],
    );
    let source_snapshot = snapshot(
        "Source FC",
        100,
        squad("Source Player", 5002..5027, |index| 7001 + index as i64),
    );
    let mut destination_members = vec![member("Move Me", Some(9001))];
    destination_members.extend(squad(
        "Destination Player",
        destination_ids[..10].iter().copied(),
        |index| 9002 + index as i64,
    ));
    let destination_snapshot = snapshot("Destination FC", 200, destination_members);
    let mut player_names = labels("Destination Player", destination_ids.iter().copied());
    player_names.extend(labels("Source Player", source_ids.iter().copied()));
    player_names.insert(5001, "Move Me".to_owned());

    let club_identity = identity(&[(100, 10), (200, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, source_ids.clone()), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![source_snapshot, destination_snapshot];
    run.player_names = player_names;
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        [(Some(5001), TransferType::SquadRegistration)]
    );
}

// py: test_complete_squad_snapshot_releases_stale_current_roster_player
#[test]
fn complete_squad_snapshot_releases_stale_current_roster_player() {
    let current_ids = roster(3001..3018);
    let matcher = matcher_owned(
        &named("Player", current_ids.iter().copied()),
        HashMap::new(),
        &[("Example FC", 10)],
    );
    let members = squad(
        "Player",
        current_ids[..current_ids.len() - 1].iter().copied(),
        |index| 5000 + index as i64,
    );

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(10, current_ids.clone())], &[10]);
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Example FC", 42, members)];
    run.player_names = labels("Player", current_ids.iter().copied());
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        vec![(Some(3017), TransferType::SquadRelease)]
    );
    let output = plan(
        &matched,
        &[team(10, &current_ids)],
        &club_set(&[10]),
        &NoOverflow,
        &[],
        true,
        &HashMap::new(),
    );
    assert_eq!(actions(&output), vec![("release", Some(10))]);
}

// py: test_snapshot_exact_name_survives_position_label_mismatch
#[test]
fn snapshot_exact_name_survives_position_label_mismatch() {
    let baturina_id = 141911;
    let mut current_ids = vec![baturina_id];
    current_ids.extend(3001..3017);
    let mut players = vec![("Martin Baturina".to_owned(), baturina_id)];
    players.extend(named("Player", current_ids[1..].iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::from([(baturina_id, attrs("AMF", 22))]),
        &[("Example FC", 10)],
    );
    let mut members = vec![SquadMember {
        position: "LW".to_owned(),
        age: 23,
        ..member("Martin Baturina", Some(9001))
    }];
    members.extend(squad(
        "Player",
        current_ids[1..current_ids.len() - 1].iter().copied(),
        |index| 9002 + index as i64,
    ));

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(10, current_ids.clone())], &[10]);
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Example FC", 42, members)];
    run.player_names = labels("Player", current_ids.iter().copied());
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        vec![(Some(3016), TransferType::SquadRelease)]
    );
}

// py: test_snapshot_short_aliases_use_local_shirt_and_position_before_releases
#[test]
fn snapshot_short_aliases_use_local_shirt_and_position_before_releases() {
    let allan_id = 35001;
    let wrong_savio_id = 35002;
    let savinho_id = 35003;
    let city_extras = roster(35100..35115);
    let spurs_extras = roster(35200..35215);
    let unrelated_allan_id = 35300;
    let city_ids: Vec<u32> = [allan_id]
        .into_iter()
        .chain(city_extras.iter().copied())
        .collect();
    let spurs_ids: Vec<u32> = [wrong_savio_id, savinho_id]
        .into_iter()
        .chain(spurs_extras.iter().copied())
        .collect();

    let mut player_names: Vec<(u32, String)> = vec![
        (allan_id, "Allan Andrade".to_owned()),
        (wrong_savio_id, "Sávio".to_owned()),
        (savinho_id, "Savinho".to_owned()),
        (unrelated_allan_id, "Allan".to_owned()),
    ];
    player_names.extend(
        city_extras
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, format!("City Player {index}"))),
    );
    player_names.extend(
        spurs_extras
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, format!("Spurs Player {index}"))),
    );
    let name_of = |id: u32| -> &str {
        &player_names
            .iter()
            .find(|(player, _)| *player == id)
            .expect("known player")
            .1
    };

    let players: Vec<(String, u32)> = player_names
        .iter()
        .map(|(id, name)| (name.clone(), *id))
        .collect();
    let mut player_attrs = HashMap::from([
        (allan_id, attrs("AMF", 21)),
        (wrong_savio_id, attrs("RB", 26)),
        (savinho_id, attrs("LWF", 20)),
        (unrelated_allan_id, attrs("RW", 35)),
    ]);
    for &id in city_extras.iter().chain(&spurs_extras) {
        player_attrs.insert(id, attrs("CM", 25));
    }
    let matcher = matcher_owned(
        &players,
        player_attrs,
        &[("Manchester City", 10), ("Tottenham", 20), ("Other", 30)],
    );

    let sighting = |name: &str, fotmob: i64, position: &str, age: u32, shirt: u32| SquadMember {
        position: position.to_owned(),
        age,
        shirt_number: Some(shirt),
        ..member(name, Some(fotmob))
    };
    let mut city_members = vec![sighting("Allan", 9001, "RW", 22, 37)];
    city_members.extend(city_extras.iter().enumerate().map(|(index, &id)| {
        sighting(name_of(id), 9100 + index as i64, "CM", 25, index as u32 + 1)
    }));
    let mut spurs_members = vec![sighting("Sávio", 9201, "RW", 22, 17)];
    spurs_members.extend(spurs_extras.iter().enumerate().map(|(index, &id)| {
        sighting(name_of(id), 9300 + index as i64, "CM", 25, index as u32 + 1)
    }));

    let mut city_shirts: HashMap<u32, u32> = HashMap::from([(allan_id, 37)]);
    city_shirts.extend(
        city_extras
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, index as u32 + 1)),
    );
    let mut spurs_shirts: HashMap<u32, u32> =
        HashMap::from([(wrong_savio_id, 2), (savinho_id, 17)]);
    spurs_shirts.extend(
        spurs_extras
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, index as u32 + 1)),
    );
    let shirt_numbers: ShirtNumbers = HashMap::from([
        (10, city_shirts),
        (20, spurs_shirts),
        (30, HashMap::from([(unrelated_allan_id, 10)])),
    ]);

    let club_identity = identity(&[(42, 10), (43, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![
            (10, city_ids),
            (20, spurs_ids),
            (30, vec![unrelated_allan_id]),
        ],
        &[10, 20, 30],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![
        snapshot("Manchester City", 42, city_members),
        snapshot("Tottenham", 43, spurs_members),
    ];
    run.player_names = player_names.iter().cloned().collect();
    run.shirt_numbers = Some(shirt_numbers);
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        vec![(Some(wrong_savio_id), TransferType::SquadRelease)]
    );
}

// py: test_snapshot_does_not_release_player_from_current_transfer_event
#[test]
fn snapshot_does_not_release_player_from_current_transfer_event() {
    let source_ids = roster(3301..3314);
    let destination_ids = roster(3401..3417);
    let incoming_id = source_ids[0];
    let everyone: Vec<u32> = source_ids.iter().chain(&destination_ids).copied().collect();
    let matcher = matcher_owned(
        &named("Player", everyone.iter().copied()),
        HashMap::new(),
        &[("Source FC", 10), ("Destination FC", 20)],
    );
    let incoming = dated(
        transfer(
            &format!("Player {incoming_id}"),
            "Source FC",
            "Destination FC",
        ),
        "2026-10-01",
        TransferType::Transfer,
    );
    let members = squad("Player", destination_ids.iter().copied(), |index| {
        9500 + index as i64
    });

    let club_identity = identity(&[(42, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, source_ids.clone()), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.transfers = vec![incoming];
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Destination FC", 42, members)];
    run.player_names = labels("Player", everyone.iter().copied());
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        vec![(Some(incoming_id), TransferType::Transfer)]
    );
}

// py: test_squad_releases_precede_shirt_updates
#[test]
fn squad_releases_precede_shirt_updates() {
    let current_ids = roster(3301..3319);
    let matcher = matcher_owned(
        &named("Player", current_ids.iter().copied()),
        HashMap::new(),
        &[("Example FC", 10)],
    );
    let members = squad(
        "Player",
        current_ids[..current_ids.len() - 1].iter().copied(),
        |index| 9001 + index as i64,
    );

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(10, current_ids.clone())], &[10]);
    run.transfers = vec![shirt_update("Player 3301", "Example FC", 17, 42, 9001)];
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Example FC", 42, members)];
    run.player_names = labels("Player", current_ids.iter().copied());
    let matched = run.run().matched;

    assert_eq!(
        kinds(&matched),
        vec![
            (Some(3318), TransferType::SquadRelease),
            (Some(3301), TransferType::ShirtNumberUpdate),
        ]
    );
}

// py: test_squad_snapshot_falls_back_when_historical_identity_is_stale
#[test]
fn squad_snapshot_falls_back_when_historical_identity_is_stale() {
    let current_ids = roster(3201..3218);
    let stale_external_id = 5000;
    let matcher = matcher_owned(
        &named("Player", current_ids.iter().copied()),
        HashMap::new(),
        &[("Example FC", 10)],
    );
    let last = current_ids.len() - 1;
    let members = squad("Player", current_ids.iter().copied(), |index| {
        if index == last {
            stale_external_id
        } else {
            6000 + index as i64
        }
    });

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(10, current_ids.clone())], &[10]);
    run.history = vec![HistoryEntry {
        player_id: Some(9999),
        fotmob_player_id: Some(stale_external_id),
        ..HistoryEntry::default()
    }];
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Example FC", 42, members)];
    run.player_names = labels("Player", current_ids.iter().copied());
    let matched = run.run().matched;

    assert!(matched.is_empty(), "unexpected matches: {matched:?}");
}

// py: test_incomplete_squad_snapshot_does_not_release_roster_players
#[test]
fn incomplete_squad_snapshot_does_not_release_roster_players() {
    let current_ids = roster(3101..3118);
    let matcher = matcher_owned(
        &named("Player", current_ids.iter().copied()),
        HashMap::new(),
        &[("Example FC", 10)],
    );
    let members = squad("Player", current_ids[..10].iter().copied(), |_| 0)
        .into_iter()
        .map(|member| SquadMember {
            player_id_fotmob: None,
            ..member
        })
        .collect();
    let mut incomplete = snapshot("Example FC", 42, members);
    incomplete.complete = false;

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(&matcher, vec![(10, current_ids.clone())], &[10]);
    run.identity = Some(&club_identity);
    run.snapshots = vec![incomplete];
    let matched = run.run().matched;

    assert!(matched.is_empty(), "unexpected matches: {matched:?}");
}

// py: test_snapshot_release_not_suppressed_by_release_from_other_club
#[test]
fn snapshot_release_not_suppressed_by_release_from_other_club() {
    let current_ids = roster(3001..3018);
    let other_ids = roster(4001..4018);
    let everyone: Vec<u32> = current_ids.iter().chain(&other_ids).copied().collect();
    let matcher = matcher_owned(
        &named("Player", everyone.iter().copied()),
        HashMap::new(),
        &[("Example FC", 10), ("Other FC", 20)],
    );
    let members = squad(
        "Player",
        current_ids[..current_ids.len() - 1].iter().copied(),
        |index| 5000 + index as i64,
    );
    let stale_feed_release = dated(
        transfer("Player 3017", "Other FC", "Free Agent"),
        "2026-08-01",
        TransferType::FreeTransfer,
    );

    let club_identity = identity(&[(42, 10)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, current_ids.clone()), (20, other_ids.clone())],
        &[10, 20],
    );
    run.transfers = vec![stale_feed_release];
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Example FC", 42, members)];
    run.player_names = labels("Player", current_ids.iter().copied());
    let matched = run.run().matched;

    let found: Vec<_> = matched
        .iter()
        .map(|item| (item.player_id, item.from, item.transfer.transfer_type))
        .collect();
    assert!(
        found.contains(&(Some(3017), Side::Team(10), TransferType::SquadRelease)),
        "missing snapshot release in {found:?}"
    );
}

// py: test_live_squad_move_blocked_by_low_coverage_is_reported
#[test]
fn live_squad_move_blocked_by_low_coverage_is_reported() {
    let destination_ids = roster(4001..4031);
    let source_ids = roster(3001..3020);
    let mut players = vec![("Mover Guy".to_owned(), 3001)];
    players.extend(named("Player", destination_ids.iter().copied()));
    let matcher = matcher_owned(
        &players,
        HashMap::new(),
        &[("Source FC", 10), ("Destination FC", 20)],
    );
    // 7 of the 30 players in the save: it may be another club's squad.
    let mut members = vec![member("Mover Guy", Some(9001))];
    members.extend(squad(
        "Player",
        destination_ids[..7].iter().copied(),
        |index| destination_ids[index] as i64,
    ));
    members.extend(squad("Stranger", 1..5, |index| 9100 + index as i64));

    let club_identity = identity(&[(200, 20)], Some(&matcher));
    let mut run = MatchRun::new(
        &matcher,
        vec![(10, source_ids), (20, destination_ids.clone())],
        &[10, 20],
    );
    run.identity = Some(&club_identity);
    run.snapshots = vec![snapshot("Destination FC", 200, members)];
    let output = run.run();

    assert!(
        !output
            .matched
            .iter()
            .any(|item| item.player_id == Some(3001))
    );
    let skipped: Vec<_> = output
        .report
        .skipped
        .iter()
        .map(|item| {
            (
                item.player_name.as_str(),
                item.reason.as_str(),
                item.relevant,
                item.fotmob_player_id,
            )
        })
        .collect();
    assert_eq!(
        skipped,
        vec![("Mover Guy", "snapshot_coverage_low", true, Some(9001))]
    );
}

fn unread(team_id_fotmob: i64, exists: bool) -> UnreadClub {
    UnreadClub {
        team_id_fotmob,
        exists,
        reason: "HTTP 503".to_owned(),
    }
}

/// Drops the first player of a full roster that nobody protects.
struct FirstUnprotected;

impl OverflowSelector for FirstUnprotected {
    fn find_candidate(
        &self,
        _: u32,
        incoming: u32,
        roster: &[u32],
        protected: &HashSet<u32>,
    ) -> Option<u32> {
        roster
            .iter()
            .copied()
            .find(|id| *id != 0 && *id != incoming && !protected.contains(id))
    }
}

/// Old Club (FotMob 777, save 10) has Mover Guy (3001) and 3002..3022 in the
/// save, New Club (888, 20) has 4001..4021.
fn plan_two_clubs(scrape: &ScrapeResult) -> Plan {
    plan_two_clubs_knowing(HashMap::new(), scrape)
}

/// The same with what the game knows of some players.
fn plan_two_clubs_knowing(attrs: HashMap<u32, PlayerAttrs>, scrape: &ScrapeResult) -> Plan {
    plan_two_clubs_and("Mover Guy", attrs, scrape)
}

/// The same with another name for Mover Guy.
fn plan_two_clubs_and(
    mover: &str,
    attrs: HashMap<u32, PlayerAttrs>,
    scrape: &ScrapeResult,
) -> Plan {
    let mut players = vec![(mover.to_owned(), 3001), ("Signing Guy".to_owned(), 5001)];
    players.extend(named("Old Player", 3002..3041));
    players.extend(named("New Player", 4001..4021));
    let matcher = matcher_owned(&players, attrs, &[("Old Club", 10), ("New Club", 20)]);
    let club_identity = identity(&[(777, 10), (888, 20)], Some(&matcher));
    let names: HashMap<u32, String> = players.into_iter().map(|(name, id)| (id, name)).collect();
    // A transfer into Old Club finds it full.
    let old_size = if scrape.transfers.is_empty() {
        3001..3022
    } else {
        3001..3041
    };
    plan_transfers(&PlanInput {
        scrape,
        matcher: &matcher,
        club_identity: Some(&club_identity),
        threshold: 80.0,
        rosters: &[team(10, &ids(old_size)), team(20, &ids(4001..4021))],
        club_ids: &club_set(&[10, 20]),
        history: &[],
        player_names: &names,
        overflow: &FirstUnprotected,
        allow_overflow_release: true,
        today: chrono::NaiveDate::from_ymd_opt(2026, 10, 24).unwrap(),
        squad_moves: true,
    })
}

fn planned(plan: &Plan) -> Vec<(RosterAction, Option<u32>, Side)> {
    plan.roster_actions
        .iter()
        .map(|action| (action.action, action.matched.player_id, action.matched.to))
        .collect()
}

#[test]
fn nobody_is_released_while_the_squad_he_may_have_joined_is_unread() {
    let old_squad = snapshot(
        "Old Club",
        777,
        squad("Old Player", 3002..3022, |index| 6000 + index as i64),
    );
    let mut new_members = squad("New Player", 4001..4021, |index| 7000 + index as i64);
    new_members.push(member("Mover Guy", Some(9001)));
    let new_squad = snapshot("New Club", 888, new_members);

    // Both squads seen: he has moved.
    let plan = plan_two_clubs(&ScrapeResult {
        squad_snapshots: vec![old_squad.clone(), new_squad],
        ..ScrapeResult::default()
    });
    assert_eq!(
        planned(&plan),
        [(RosterAction::Move, Some(3001), Side::Team(20))]
    );

    // New Club's page failed: he only looks released.
    let plan = plan_two_clubs(&ScrapeResult {
        squad_snapshots: vec![old_squad.clone()],
        unread_clubs: vec![unread(888, true)],
        ..ScrapeResult::default()
    });
    assert_eq!(planned(&plan), []);
    let held: Vec<_> = plan
        .skipped
        .iter()
        .map(|row| {
            (
                row.player_name.as_str(),
                row.from_team.as_str(),
                row.reason.as_str(),
                row.relevant && row.retryable,
            )
        })
        .collect();
    assert_eq!(held, [("Mover Guy", "Old Club", "clubs_unread", true)]);

    // An id FotMob does not know hides no squad.
    let plan = plan_two_clubs(&ScrapeResult {
        squad_snapshots: vec![old_squad],
        unread_clubs: vec![unread(888, false)],
        ..ScrapeResult::default()
    });
    assert_eq!(
        planned(&plan),
        [(RosterAction::Release, Some(3001), Side::Outside)]
    );
}

#[test]
fn a_club_whose_squad_is_unread_drops_nobody_to_make_room() {
    let signing = dated(
        Transfer {
            to_club_id_fotmob: Some(777),
            ..transfer("Signing Guy", "Free Agent", "Old Club")
        },
        "2026-10-20",
        TransferType::Transfer,
    );
    let scrape = |unread_clubs| ScrapeResult {
        transfers: vec![signing.clone()],
        unread_clubs,
        ..ScrapeResult::default()
    };
    let plan = plan_two_clubs(&scrape(Vec::new()));
    assert_eq!(
        planned(&plan),
        [(RosterAction::Add, Some(5001), Side::Team(10))]
    );
    assert_eq!(plan.roster_actions[0].overflow_player_id, Some(3001));

    let plan = plan_two_clubs(&scrape(vec![unread(777, true)]));
    assert_eq!(
        planned(&plan),
        [(RosterAction::Skip, Some(5001), Side::Team(10))]
    );
    assert_eq!(plan.roster_actions[0].reason, "destination_roster_full");
    assert!(plan.skipped.iter().all(|row| row.retryable));
}

/// What `source` says about the way of `player`, undated.
fn report(source: &str, player: &str, from: &str, to: &str) -> Transfer {
    Transfer {
        sources: vec![source.to_owned()],
        source_urls: vec![format!("https://{source}/")],
        ..transfer(player, from, to)
    }
}

/// Why nobody was released: player and reason.
fn kept(plan: &Plan) -> Vec<(&str, &str)> {
    let rows = plan.skipped.iter();
    rows.map(|row| (row.player_name.as_str(), row.reason.as_str()))
        .collect()
}

#[test]
fn the_young_and_whoever_may_be_listed_under_another_name_stay() {
    let without_him = || squad("Old Player", 3002..3022, |index| 6000 + index as i64);
    let plan_with = |age: u32, members: Vec<SquadMember>, reports: Vec<Transfer>| {
        let attrs = PlayerAttrs {
            age,
            ..PlayerAttrs::default()
        };
        plan_two_clubs_knowing(
            HashMap::from([(3001, attrs)]),
            &ScrapeResult {
                squad_snapshots: vec![snapshot("Old Club", 777, members)],
                reports,
                ..ScrapeResult::default()
            },
        )
    };
    let gone = || vec![report("wikipedia", "Mover Guy", "Old Club", "Far Away FC")];
    let by_the_squad = [(3001, "fotmob".to_owned())];
    let by_both = [(3001, "fotmob+wikipedia".to_owned())];

    // Live squads leave out the academy; a report says he is not in it.
    assert_eq!(
        released(&plan_with(24, without_him(), Vec::new())),
        by_the_squad
    );
    let plan = plan_with(23, without_him(), Vec::new());
    assert_eq!(released(&plan), []);
    assert_eq!(kept(&plan), [("Mover Guy", "young_player_kept")]);
    assert_eq!(released(&plan_with(23, without_him(), gone())), by_both);

    // Nobody knows who the other Guy is.
    let mut with_another = without_him();
    with_another.push(member("Someother Guy", Some(9100)));
    for reports in [Vec::new(), gone()] {
        let plan = plan_with(30, with_another.clone(), reports);
        assert_eq!(released(&plan), []);
        assert_eq!(kept(&plan), [("Mover Guy", "similar_name_in_squad")]);
    }
}

/// FotMob lists `Pedro Gonçalves` as `Pote`.
#[test]
fn whoever_is_like_a_listed_stranger_in_everything_but_the_name_stays() {
    let plan_with = |height: u32, reports: Vec<Transfer>| {
        let known = PlayerAttrs {
            position: "LWF".to_owned(),
            age: 27,
            height: 173,
            countries: &["POR"],
            ..PlayerAttrs::default()
        };
        let mut members = squad("Old Player", 3002..3022, |index| 6000 + index as i64);
        members.push(SquadMember {
            position: "LW".to_owned(),
            country: "POR".to_owned(),
            age: 27,
            height,
            ..member("Pote", Some(9100))
        });
        plan_two_clubs_knowing(
            HashMap::from([(3001, known)]),
            &ScrapeResult {
                squad_snapshots: vec![snapshot("Old Club", 777, members)],
                reports,
                ..ScrapeResult::default()
            },
        )
    };
    let plan = plan_with(173, Vec::new());
    assert_eq!(released(&plan), []);
    assert_eq!(kept(&plan), [("Mover Guy", "other_name_in_squad")]);
    assert!(plan.skipped[0].detail.contains("Pote"));
    let plan = plan_with(174, Vec::new());
    assert_eq!(released(&plan), [(3001, "fotmob".to_owned())]);
    // A report about him says more.
    let gone = report("wikipedia", "Mover Guy", "Old Club", "Far Away FC");
    let plan = plan_with(173, vec![gone]);
    assert_eq!(released(&plan), [(3001, "fotmob+wikipedia".to_owned())]);
}

/// Old Club's live squad has `known` of the 21 players of the save and enough
/// strangers to be whole.
fn old_squad_with(known: std::ops::Range<u32>) -> SquadSnapshot {
    let mut members = squad("Old Player", known, |index| 6000 + index as i64);
    members.extend((0..11).map(|index| member(&format!("Zz Stranger{index}"), Some(9100 + index))));
    snapshot("Old Club", 777, members)
}

fn released(plan: &Plan) -> Vec<(u32, String)> {
    plan.roster_actions
        .iter()
        .filter(|action| action.action == RosterAction::Release)
        .map(|action| {
            (
                action.matched.player_id.unwrap(),
                action.matched.transfer.sources.join("+"),
            )
        })
        .collect()
}

#[test]
fn whom_the_live_squad_lacks_and_a_report_sent_off_is_released() {
    // 8 of 21: too few to release everybody else, enough to be the same club.
    let thin = || old_squad_with(3002..3010);
    let plan_with = |reports: Vec<Transfer>| {
        plan_two_clubs(&ScrapeResult {
            squad_snapshots: vec![thin()],
            reports,
            ..ScrapeResult::default()
        })
    };
    assert_eq!(released(&plan_with(Vec::new())), []);
    let gone = |player: u32, sources: &str| (player, format!("fotmob+{sources}"));
    for to in ["Far Away FC", "Free Agent"] {
        let plan = plan_with(vec![report("wikipedia", "Mover Guy", "Old Club", to)]);
        assert_eq!(released(&plan), [gone(3001, "wikipedia")], "to {to}");
    }
    // With 4 of 21 it may be another club's squad.
    let plan = plan_two_clubs(&ScrapeResult {
        squad_snapshots: vec![old_squad_with(3002..3006)],
        reports: vec![report("wikipedia", "Mover Guy", "Old Club", "Far Away FC")],
        ..ScrapeResult::default()
    });
    assert_eq!(released(&plan), []);
    // Word order is the source's own.
    let plan = plan_with(vec![
        report("wikipedia", "Mover Guy", "Old Club", "Far Away FC"),
        report("soccerway", "Guy Mover", "Old Club", "Far Away"),
    ]);
    assert_eq!(released(&plan), [gone(3001, "wikipedia+soccerway")]);

    for (what, reports) in [
        (
            "his club has him",
            vec![report(
                "wikipedia",
                "Old Player 3002",
                "Old Club",
                "Far Away FC",
            )],
        ),
        (
            "it is about another club",
            vec![report(
                "wikipedia",
                "Mover Guy",
                "Far Away FC",
                "Free Agent",
            )],
        ),
        (
            "he may be at a club of the save that nobody has seen",
            vec![report("wikipedia", "Mover Guy", "Old Club", "New Club")],
        ),
        (
            "the second team is the same club",
            vec![report("wikipedia", "Mover Guy", "Old Club", "Old Club II")],
        ),
        (
            "even if it has a name of its own",
            vec![report("wikipedia", "Mover Guy", "Old Club", "Club NXT")],
        ),
        (
            "it is still to come",
            vec![Transfer {
                date: "2027-01-01".to_owned(),
                ..report("wikipedia", "Mover Guy", "Old Club", "Far Away FC")
            }],
        ),
        (
            "he was lent and is back",
            vec![Transfer {
                date: "2026-02-01".to_owned(),
                ends: "2026-06-30".to_owned(),
                transfer_type: TransferType::Loan,
                ..report("fotmob", "Mover Guy", "Old Club", "Far Away FC")
            }],
        ),
    ] {
        assert_eq!(released(&plan_with(reports)), [], "{what}");
    }
}

/// Old Club's whole squad, which lacks Mover Guy.
fn old_squad_without_him() -> SquadSnapshot {
    let members = squad("Old Player", 3002..3022, |index| 6000 + index as i64);
    snapshot("Old Club", 777, members)
}

/// New Club's squad, or who of it played last.
fn new_squad_with(known: std::ops::Range<u32>, complete: bool) -> SquadSnapshot {
    let members = squad("New Player", known, |index| 7000 + index as i64);
    SquadSnapshot {
        complete,
        ..snapshot("New Club", 888, members)
    }
}

#[test]
fn whoever_may_be_at_an_unseen_club_of_the_save_is_not_released() {
    let plan_with = |others: Option<SquadSnapshot>, reports: Vec<Transfer>| {
        plan_two_clubs(&ScrapeResult {
            squad_snapshots: [old_squad_without_him()]
                .into_iter()
                .chain(others)
                .collect(),
            reports,
            ..ScrapeResult::default()
        })
    };
    let joined = || vec![report("soccerway", "Guy Mover", "Old Club", "New Club")];
    let gone = |sources: &str| [(3001, sources.to_owned())];
    assert_eq!(released(&plan_with(None, Vec::new())), gone("fotmob"));

    // Who played last there does not tell who else is there.
    for squad in [None, Some(new_squad_with(4001..4013, false))] {
        let plan = plan_with(squad, joined());
        assert_eq!(released(&plan), []);
        assert_eq!(kept(&plan), [("Mover Guy", "new_club_unconfirmed")]);
        assert!(plan.skipped[0].detail.contains("has him at New Club"));
    }
    let seen = plan_with(Some(new_squad_with(4001..4021, true)), joined());
    assert_eq!(released(&seen), gone("fotmob+soccerway"));
}

#[test]
fn who_played_last_is_at_the_club_and_so_may_be_the_others() {
    let mut played = new_squad_with(4001..4013, false);
    played.members.push(member("Mover Guy", Some(8001)));
    let plan = plan_two_clubs(&ScrapeResult {
        squad_snapshots: vec![played],
        ..ScrapeResult::default()
    });
    let moved: Vec<_> = plan
        .roster_actions
        .iter()
        .map(|action| (action.action, action.matched.player_id, action.matched.to))
        .collect();
    assert_eq!(
        moved,
        [(RosterAction::Move, Some(3001), Side::Team(20))],
        "whoever did not play stays"
    );

    // A report is not borne out by a line-up without him.
    let sold = |complete: bool| {
        plan_two_clubs(&ScrapeResult {
            squad_snapshots: vec![SquadSnapshot {
                complete,
                ..old_squad_with(3002..3010)
            }],
            reports: vec![report("wikipedia", "Mover Guy", "Old Club", "Far Away FC")],
            ..ScrapeResult::default()
        })
    };
    assert_eq!(released(&sold(false)), []);
    assert_eq!(released(&sold(true)).len(), 1);
}

#[test]
fn a_report_of_a_single_word_is_about_whoever_is_called_just_that() {
    let released_by = |reported: &str| {
        let scrape = ScrapeResult {
            squad_snapshots: vec![old_squad_with(3002..3010)],
            reports: vec![report("wikipedia", reported, "Old Club", "Far Away FC")],
            ..ScrapeResult::default()
        };
        released(&plan_two_clubs_and("Pedrinho", HashMap::new(), &scrape))
    };
    assert_eq!(
        released_by("Pedrinho"),
        [(3001, "fotmob+wikipedia".to_owned())]
    );
    assert_eq!(released_by("Pedrinho Santos"), []);
}
