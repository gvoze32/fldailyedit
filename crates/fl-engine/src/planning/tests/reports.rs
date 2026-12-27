//! Whom a report that somebody left a club is about, and whether he still is
//! away.

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use fl_sources::model::Transfer;

use super::support::*;
use crate::matcher::{AgeScale, PlayerAttrs};
use crate::planning::Reports;
use crate::planning::identity::Judge;
use crate::planning::reports::SeenClubs;

const HOME: u32 = 10;
const ELSEWHERE: u32 = 20;
/// FotMob's ids.
const HOME_ID: i64 = 910;
const ELSEWHERE_ID: i64 = 920;

/// How many `reports` tell that the first of `players`, who all are at home,
/// has left. The others are `known` by their FotMob ids.
fn departures(players: &[(&str, &str)], known: &[(i64, usize)], reports: &[Transfer]) -> usize {
    departures_of(players, players.len(), known, reports)
}

/// The same with only the first `here` of the players still at home.
fn departures_of(
    players: &[(&str, &str)],
    here: usize,
    known: &[(i64, usize)],
    reports: &[Transfer],
) -> usize {
    let ids: Vec<u32> = (0..players.len() as u32).map(|at| 40_000 + at).collect();
    let names: Vec<(String, u32)> = players
        .iter()
        .zip(&ids)
        .map(|((name, _), &id)| ((*name).to_owned(), id))
        .collect();
    let attrs = players.iter().zip(&ids).map(|((_, position), &id)| {
        let attrs = PlayerAttrs {
            position: (*position).to_owned(),
            ..PlayerAttrs::default()
        };
        (id, attrs)
    });
    let clubs = [("Home", HOME), ("Elsewhere", ELSEWHERE)];
    let matcher = matcher_owned(&names, attrs.collect(), &clubs);
    let identity = identity(
        &[(HOME_ID, HOME), (ELSEWHERE_ID, ELSEWHERE)],
        Some(&matcher),
    );
    let known: HashMap<i64, u32> = known.iter().map(|&(id, at)| (id, ids[at])).collect();
    let judge = Judge {
        matcher: &matcher,
        threshold: 80.0,
        ages: AgeScale::default(),
    };
    let today = NaiveDate::from_ymd_opt(2026, 10, 26).unwrap();
    let reports = Reports::new(&matcher, Some(&identity), reports);
    let clubs = SeenClubs {
        identity: Some(&identity),
        unseen: BTreeSet::new(),
    };
    let departures = reports.departures(judge, &known, &clubs, today);
    departures.of(HOME, ids[0], &ids[..here]).len()
}

/// Somebody left home for a club that is not in the save.
fn left(name: &str, date: &str) -> Transfer {
    Transfer {
        date: date.to_owned(),
        ..transfer(name, "Home", "Far Away FC")
    }
}

/// The same from FotMob, which knows who he is and what he plays.
fn left_on_fotmob(name: &str, id: i64, position: &str, date: &str) -> Transfer {
    Transfer {
        player_id_fotmob: Some(id),
        from_club_id_fotmob: Some(HOME_ID),
        position: position.to_owned(),
        ..left(name, date)
    }
}

#[test]
fn a_report_about_somebody_of_a_similar_name_says_nothing() {
    let berrio = ("Cristian Berrío", "CB");
    let barrios = ("Cristian Barrios", "LWF");
    let there = [berrio, barrios];
    let fotmob = || left_on_fotmob("Cristian Barrios", 972_467, "LW", "2026-08-01");
    let other = || left("Cristian Barrios", "2026-08-01");

    // Names are spelled in many ways.
    assert_eq!(departures(&[berrio], &[], &[other()]), 1);
    // FotMob's id tells whom it means.
    let known = [(972_467, 1)];
    assert_eq!(departures_of(&there, 1, &known, &[fotmob()]), 0);
    assert_eq!(departures(&[berrio], &[(972_467, 0)], &[fotmob()]), 1);
    // Then the other sources mean him too, though he is gone by now.
    assert_eq!(departures_of(&there, 1, &known, &[fotmob(), other()]), 0);
    assert_eq!(departures(&there, &[], &[other()]), 0);
    // Without that, the position tells.
    assert_eq!(departures(&[berrio], &[], &[fotmob()]), 0);
    let same_name = left_on_fotmob("Cristian Berrío", 1, "LW", "2026-08-01");
    assert_eq!(departures(&[berrio], &[], &[same_name]), 1);

    // Which is loose, and does not count against the whole name.
    for (player, reported, position) in [
        (("Rudi Molotnikov", "RMF"), "Rudi Allan Molotnikov", "ST"),
        (("Isaias Del Pupo", "RMF"), "Isaías Delpupo", "RW"),
        (
            ("Miguel Silveira", "RWF"),
            "Miguel Silveira dos Santos",
            "CM",
        ),
    ] {
        let report = left_on_fotmob(reported, 1, position, "2026-08-01");
        assert_eq!(departures(&[player], &[], &[report]), 1, "{reported}");
    }
    let keeper = left_on_fotmob("Rudi Allan Molotnikov", 1, "GK", "2026-08-01");
    let molotnikov = ("Rudi Molotnikov", "RMF");
    assert_eq!(departures(&[molotnikov], &[], &[keeper]), 0);

    let barnett = ("L Williams-Barnett", "AMF");
    let lankshear = left("Will Lankshear", "2026-08-01");
    assert_eq!(departures(&[barnett], &[], &[lankshear]), 0);
}

#[test]
fn whoever_is_back_has_not_left() {
    let yeboah = ("Ephrahim Yeboah", "CF");
    let of = |reports: &[Transfer]| departures(&[yeboah], &[], reports);
    let loan = |ends: &str| Transfer {
        starts: "2026-09-01".to_owned(),
        ends: ends.to_owned(),
        ..left_on_fotmob("Ephrahim Yeboah", 7, "ST", "2026-08-29")
    };
    let elsewhere = |date: &str| left("Yeboah Ephrahim", date);
    let listed = |window: &str| Transfer {
        source_urls: vec![format!(
            "https://en.wikipedia.org/wiki/List_of_English_football_transfers_{window}"
        )],
        ..elsewhere("")
    };
    let back = |date: &str| Transfer {
        date: date.to_owned(),
        ..transfer("Yeboah Ephrahim", "Far Away FC", "Home")
    };

    // Only FotMob knows when a loan ends.
    assert_eq!(of(&[loan("2027-05-31"), elsewhere("2026-08-30")]), 2);
    assert_eq!(of(&[loan("2026-10-25"), elsewhere("2026-08-30")]), 0);
    assert_eq!(of(&[loan("2026-10-25"), elsewhere("")]), 0);
    assert_eq!(of(&[loan("2026-10-25"), listed("summer_2026")]), 0);
    let in_winter = Transfer {
        starts: "2026-01-20".to_owned(),
        ends: "2026-06-30".to_owned(),
        ..loan("")
    };
    assert_eq!(of(&[in_winter.clone(), listed("winter_2026")]), 0);
    assert_eq!(of(&[in_winter, listed("summer_2026")]), 1);
    // He has left again since.
    let again = [loan("2026-10-10"), elsewhere("2026-10-20")];
    assert_eq!(of(&again), 1);

    // Others report that he returned.
    assert_eq!(of(&[elsewhere("2026-08-30")]), 1);
    assert_eq!(of(&[elsewhere("2026-08-30"), back("2026-10-24")]), 0);
    assert_eq!(of(&[back("2026-06-30"), elsewhere("2026-08-30")]), 1);
    assert_eq!(of(&[listed("winter_2026"), back("2026-06-30")]), 0);
    assert_eq!(of(&[back("2026-01-22"), listed("summer_2026")]), 1);
    // He came back from a loan only to be sold, which was known before.
    assert_eq!(of(&[elsewhere("2026-06-12"), back("2026-06-30")]), 1);
    // That is still to come.
    assert_eq!(of(&[elsewhere("2026-08-30"), back("2027-06-30")]), 1);
}
