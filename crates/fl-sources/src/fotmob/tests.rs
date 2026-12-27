//! Behavioral tests of the FotMob scraper on synthetic payloads; real-data
//! parity lives in `parity_fotmob.rs`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::page::rendered_team;
use super::parse::{
    extract_captain, extract_squad_members, extract_squad_snapshot,
    extract_transfers_from_team_data, formation_from_match_page, latest_team_match_page,
    parse_fotmob_item, shirt_number_updates,
};
use super::{ClubsRequest, FotmobError, FotmobOptions, FotmobScraper, team_page_url};
use crate::http::{BoxFuture, HttpClient, Request, Response, Transport, TransportError};
use crate::leagues::TeamLeague;
use crate::model::{ClubPage, PageTable, Transfer, TransferType, UnreadClub, merge_transfers};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-08-03T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn day(text: &str) -> chrono::NaiveDate {
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

// ---------------------------------------------------------------------------
// Scripted transport
// ---------------------------------------------------------------------------

type Outcome = Result<Response, TransportError>;

fn status(code: u16) -> Outcome {
    Ok(Response {
        status: code,
        headers: Default::default(),
        body: b"<html></html>".to_vec(),
    })
}

/// The page of club `id` embedding `payload`.
fn page(id: i64, payload: &Value) -> Outcome {
    status(200).map(|response| Response {
        body: rendered_team(id, payload).into_bytes(),
        ..response
    })
}

/// A page without data: a challenge, or an error FotMob renders as a page.
fn blank_page() -> Outcome {
    status(200)
}

/// URL → queue of outcomes (the last one repeats); records every request.
#[derive(Default)]
struct Script {
    routes: Mutex<HashMap<String, VecDeque<Outcome>>>,
    requests: Mutex<Vec<Request>>,
}

impl Script {
    fn new(routes: Vec<(String, Vec<Outcome>)>) -> Arc<Self> {
        Arc::new(Self {
            routes: Mutex::new(
                routes
                    .into_iter()
                    .map(|(url, outcomes)| (url, outcomes.into()))
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn count(&self, url: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.url == url)
            .count()
    }

    fn total(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Transport for Script {
    fn execute<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            let mut routes = self.routes.lock().unwrap();
            let Some(queue) = routes.get_mut(&request.url) else {
                return Err(TransportError::CassetteMiss(request.url.clone()));
            };
            if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue.front().cloned().unwrap()
            }
        })
    }
}

fn scraper_over(transport: Arc<dyn Transport>, options: FotmobOptions) -> FotmobScraper {
    let http = HttpClient::builder()
        .transport(transport)
        .skip_sleeps(true)
        .build()
        .unwrap();
    FotmobScraper::new(
        http,
        FotmobOptions {
            club_cooldown: Duration::ZERO,
            ..options
        },
    )
}

fn deal(name: &str, from: &str, to: &str, date: &str) -> Value {
    json!({"name": name, "fromClub": from, "toClub": to, "transferDate": date})
}

fn names(transfers: &[Transfer]) -> Vec<&str> {
    transfers.iter().map(|t| t.player_name.as_str()).collect()
}

// ---------------------------------------------------------------------------
// Transfer items
// ---------------------------------------------------------------------------

#[test]
fn parses_free_transfer_item() {
    let item = json!({
        "name": "Kylian Mbappé", "playerId": 174119, "position": {"label": "cf", "key": "forward_short"},
        "fromClub": "Paris Saint-Germain", "fromClubFullName": "Paris Saint-Germain", "fromClubId": 9843,
        "toClub": "Real Madrid", "toClubFullName": "Real Madrid", "toClubId": 8633,
        "fee": {"feeText": "Free"}, "marketValue": 180_000_000, "onLoan": false, "contractExtension": false,
        "transferDate": "2024-07-01",
    });
    let t = parse_fotmob_item(&item).unwrap();
    assert_eq!(
        (t.position.as_str(), t.transfer_type, t.fee.as_str()),
        ("CF", TransferType::FreeTransfer, "Free")
    );
    assert_eq!(
        (t.from_club_id_fotmob, t.player_id_fotmob, t.market_value),
        (Some(9843), Some(174119), 180_000_000)
    );
    assert!(!t.is_loan);
    assert_eq!(t.date, "2024-07-01");
}

#[test]
fn loan_end_of_loan_and_fee_text_rules() {
    let loan = parse_fotmob_item(&json!({"name": "A", "fromClub": "X", "toClub": "Y", "onLoan": true, "fee": {"feeText": "loan"}})).unwrap();
    assert_eq!(
        (loan.transfer_type, loan.is_loan),
        (TransferType::Loan, true)
    );
    let back = parse_fotmob_item(&json!({"name": "A", "fromClub": "X", "toClub": "Y", "onLoan": true, "fee": {"feeText": "End of loan"}})).unwrap();
    assert_eq!(
        (back.transfer_type, back.is_loan),
        (TransferType::EndOfLoan, false)
    );
    let paid = parse_fotmob_item(&json!({"name": "A", "fromClub": "X", "toClub": "Y", "fee": {"feeText": "fee", "value": 25_000_000}})).unwrap();
    assert_eq!(
        (paid.transfer_type, paid.fee.as_str()),
        (TransferType::Transfer, "€25,000,000")
    );
}

#[test]
fn extensions_and_nameless_items_are_skipped() {
    assert!(parse_fotmob_item(&json!({"name": "Saka", "fromClub": "Arsenal", "toClub": "Arsenal", "contractExtension": true})).is_none());
    assert!(parse_fotmob_item(&json!({"name": "", "fromClub": "PSG", "toClub": "Real"})).is_none());
    assert!(parse_fotmob_item(&json!({"name": "X"})).is_none());
    assert!(parse_fotmob_item(&json!("not an object")).is_none());
}

#[test]
fn non_club_labels_become_free_agent_on_both_sides() {
    // "retired"/"career break" labels are normalized on both sides, not just the destination.
    let t =
        parse_fotmob_item(&json!({"name": "A", "fromClub": "Retired", "toClub": "Career break"}))
            .unwrap();
    assert_eq!(
        (t.from_club.as_str(), t.to_club.as_str()),
        ("Free Agent", "Free Agent")
    );
    assert_eq!(t.transfer_type, TransferType::FreeTransfer);
    let t = parse_fotmob_item(&json!({"name": "A", "fromClub": "Without club", "toClub": "Y"}))
        .unwrap();
    assert_eq!(t.from_club, "Free Agent");
}

#[test]
fn club_ids_are_kept_raw_and_unparsable_ids_are_unknown() {
    // FotMob sends -1 for "no club": kept raw (reports print it);
    // merge_transfers treats non-positive ids as unknown.
    let t = parse_fotmob_item(&json!({
        "name": "A", "fromClub": "X", "toClub": "Y", "fromClubId": -1, "toClubId": "8633", "playerId": "oops",
    }))
    .unwrap();
    assert_eq!(
        (
            t.from_club_id_fotmob,
            t.to_club_id_fotmob,
            t.player_id_fotmob
        ),
        (Some(-1), Some(8633), None)
    );
}

#[test]
fn a_free_agent_has_no_club_id() {
    let row = parse_fotmob_item(&json!({
        "name": "Reinier", "fromClub": "Free agent", "toClub": "Atlético Mineiro",
        "fromClubId": 2, "toClubId": 10272, "transferDate": "2026-08-14T10:00:00Z",
    }))
    .unwrap();
    assert_eq!(
        (row.from_club_id_fotmob, row.to_club_id_fotmob),
        (None, Some(10272))
    );
}

#[test]
fn merge_treats_non_positive_club_ids_as_unknown() {
    let unknown = Transfer {
        from_club_id_fotmob: Some(-1),
        ..transfer("P", "Leça FC", "Alverca", "2026-07-13")
    };
    let known = Transfer {
        from_club_id_fotmob: Some(77),
        to_club_id_fotmob: Some(5),
        ..transfer("P", "Leça FC", "Alverca", "2026-07-13")
    };
    let merged = merge_transfers(vec![unknown, known]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].from_club_id_fotmob, Some(77));
}

#[test]
fn non_string_fields_never_panic() {
    let t = parse_fotmob_item(&json!({
        "name": 12, "fromClub": ["x"], "toClub": "Y", "position": 5, "fee": 7, "marketValue": "abc", "transferDate": null,
    }));
    let t = t.unwrap();
    assert_eq!(
        (t.date.as_str(), t.market_value, t.fee.as_str()),
        ("", 0, "")
    );
}

// ---------------------------------------------------------------------------
// Transfer window
// ---------------------------------------------------------------------------

#[test]
fn bounded_window_keeps_undated_and_future_transfers_pending() {
    let payload = json!({"transfers": {"data": {"Players in": [
        {"name": "No Date", "fromClub": "A", "toClub": "B"},
        deal("Dated", "A", "B", "2026-07-01"),
        deal("Signed Ahead", "A", "B", "2026-09-03"),
        deal("Too Old", "A", "B", "2026-01-01"),
        "garbage",
    ]}}});
    let (kept, pending) = extract_transfers_from_team_data(
        &payload,
        Some(day("2026-06-01")),
        Some(day("2026-09-30")),
        day("2026-08-03"),
    );
    assert_eq!(names(&kept), ["Dated"]);
    assert_eq!(names(&pending), ["No Date", "Signed Ahead"]);
}

/// A deal announced on `date` that starts on `starts`.
fn deal_from(name: &str, date: &str, starts: &str) -> Value {
    let mut row = deal(name, "A", "B", date);
    row["fromDate"] = json!(starts);
    row
}

#[test]
fn a_deal_starts_when_fotmob_says_if_that_is_later() {
    let starts = |date: &str, starts: &str| {
        let deal = parse_fotmob_item(&deal_from("P", date, starts)).unwrap();
        (deal.starts.clone(), deal.effective_date().to_owned())
    };
    let ahead = "2027-01-01T00:00:00Z".to_owned();
    assert_eq!(starts("2026-11-20", &ahead), (ahead.clone(), ahead));
    // The same day, or a contract dated before the news.
    for not_later in ["2026-11-20T23:00:00Z", "2026-11-18", "soon"] {
        let news = "2026-11-20T10:00:00Z";
        assert_eq!(starts(news, not_later), (String::new(), news.to_owned()));
    }
}

#[test]
fn a_loan_ends_when_fotmob_says() {
    let ends = |is_loan: bool, end: &str| {
        let mut row = deal("P", "A", "B", "2026-02-01");
        row["onLoan"] = json!(is_loan);
        row["toDate"] = json!(end);
        parse_fotmob_item(&row).unwrap().ends
    };
    let end = "2026-06-29T00:00:00Z";
    assert_eq!(ends(true, end), end);
    // The end of a contract is no return.
    assert_eq!(ends(false, end), "");
    assert_eq!(ends(true, "soon"), "");
}

#[test]
fn a_deal_is_in_every_window_from_its_news_until_it_starts() {
    let payload = json!({"transfers": {"data": {"Players in": [
        deal_from("Starts Inside", "2026-11-20", "2027-01-01"),
        deal_from("Still To Come", "2026-12-20", "2027-07-01"),
        deal_from("Long Over", "2026-05-20", "2026-07-01"),
    ]}}});
    let (kept, pending) = extract_transfers_from_team_data(
        &payload,
        Some(day("2026-12-10")),
        Some(day("2027-01-10")),
        day("2027-01-10"),
    );
    assert_eq!(names(&kept), ["Starts Inside", "Still To Come"]);
    assert!(pending.is_empty());
}

#[test]
fn merged_reports_of_a_deal_know_when_it_starts_and_ends() {
    let news = transfer("P", "A", "B", "2026-11-20");
    let ahead = Transfer {
        starts: "2027-01-01".to_owned(),
        ends: "2027-06-29".to_owned(),
        ..news.clone()
    };
    for pair in [vec![news.clone(), ahead.clone()], vec![ahead, news]] {
        let merged = merge_transfers(pair);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].effective_date(), "2027-01-01");
        assert_eq!(merged[0].ends, "2027-06-29");
    }
}

// ---------------------------------------------------------------------------
// Squads, lineups, captains, match pages
// ---------------------------------------------------------------------------

fn squad_payload(count: i64) -> Value {
    json!({
        "details": {"name": "Example FC", "primaryLeagueId": 47},
        "squad": {"squad": [{"title": "keepers", "members": (100..100 + count).map(|id| json!({
            "id": id, "name": format!("Player {id}"), "role": {"fallback": "CMF"}, "shirtNumber": id - 99,
        })).collect::<Vec<_>>()}]},
        "overview": {"lastLineupStats": {"formation": "4-2-3-1"}},
    })
}

#[test]
fn bad_squad_member_does_not_discard_valid_members() {
    let payload = json!({"squad": {"squad": [{"members": [
        {"name": "Broken", "shirtNumber": "not-a-number"},
        {"id": "invalid-player-id", "name": "Valid", "shirtNumber": "17", "role": null, "positionIdsDesc": "ST,CAM"},
    ]}]}});
    let members = extract_squad_members(&payload, 42, "Example FC");
    let results = shirt_number_updates(&members, 42, "Example FC");
    assert_eq!(results.len(), 1);
    let valid = &results[0];
    assert_eq!(
        (
            valid.player_name.as_str(),
            valid.shirt_number,
            valid.position.as_str()
        ),
        ("Valid", Some(17), "ST")
    );
    assert_eq!(
        (valid.to_club.as_str(), valid.player_id_fotmob),
        ("Example FC", None)
    );
    assert_eq!(valid.transfer_type, TransferType::ShirtNumberUpdate);
}

#[test]
fn squad_members_carry_what_tells_namesakes_apart() {
    let payload = json!({"squad": {"squad": [{"title": "midfielders", "members": [
        {"id": 1, "name": "Seen", "ccode": "CHL", "cname": "Chile", "height": 178, "age": 24,
         "positionIdsDesc": "RW, ST,"},
        {"id": 2, "name": "Unknown", "height": null, "positionIdsDesc": null,
         "role": {"fallback": "Midfielder"}},
        {"id": 3, "name": "No Position", "role": {"fallback": " "}},
    ]}]}});
    let members = extract_squad_members(&payload, 42, "Example FC");
    let seen = &members[0];
    assert_eq!(
        (seen.country.as_str(), seen.height, seen.age),
        ("CHL", 178, 24)
    );
    assert_eq!(seen.positions, ["RW", "ST"]);
    assert_eq!(seen.position, "RW");
    let unknown = &members[1];
    assert_eq!(
        (unknown.country.as_str(), unknown.height, unknown.age),
        ("", 0, 0)
    );
    assert_eq!(unknown.positions, ["Midfielder"]);
    assert!(members[2].positions.is_empty());
}

#[test]
fn complete_snapshot_for_full_payload_and_incomplete_for_short() {
    let of = |count: i64| {
        extract_squad_snapshot(&squad_payload(count), 42, "Example FC", now().date_naive())
    };
    let snapshot = of(11);
    assert!(snapshot.complete);
    assert_eq!(snapshot.primary_league_id, Some(47));
    assert_eq!(
        (snapshot.members.len(), snapshot.members[0].player_id_fotmob),
        (11, Some(100))
    );
    assert_eq!(snapshot.members[10].position, "CMF");
    assert_eq!(snapshot.formation.as_deref(), Some("4-2-3-1"));
    assert_eq!(
        snapshot.formation_source_url,
        "https://www.fotmob.com/teams/42/squad"
    );
    assert!(!of(10).complete);
    assert!(
        extract_squad_members(&squad_payload(11), 42, "  ").is_empty(),
        "blank team name yields nothing"
    );
}

/// The page of a club without a squad, whose last match was on 5 December.
fn page_without_a_squad() -> Value {
    let player = |id: i64| {
        json!({"id": id, "name": format!("Player {id}"), "age": 20 + id, "countryCode": "TUR",
               "countryName": "Turkiye", "shirtNumber": (30 + id).to_string(),
               "usualPlayingPositionId": id % 4})
    };
    let deal = |id: i64, from: i64, day: &str| {
        json!({"name": format!("Player {id}"), "playerId": id, "fromClub": "X", "toClub": "Y",
               "fromClubId": from, "toClubId": 77, "transferDate": day})
    };
    json!({
        "details": {"name": "Example FC"},
        "squad": null,
        "overview": {"lastLineupStats": {
            "formation": "4-3-3",
            "lastMatch": {"matchId": 501},
            "starters": (1..=11).map(player).collect::<Vec<_>>(),
            "subs": [player(12), player(11), {"id": null, "name": "Nobody"}],
            "unavailable": [{"id": 13, "name": "Injured One", "age": 30, "countryCode": "IRN"}],
        }},
        "transfers": {"data": {"Players out": [
            deal(1, 42, "2026-12-08T10:00:00Z"),
            deal(2, 42, "2026-12-01T10:00:00Z"),
            deal(3, 99, "2026-12-08T10:00:00Z"),
        ]}},
        "teamForm": {"42": [
            {"resultString": "W", "linkToMatch": "/matches/a/b#502",
             "tooltipText": {"utcTime": "2026-12-09T17:00:00Z", "homeTeamId": 42, "awayTeamId": 8}},
            {"resultString": "D", "linkToMatch": "/matches/c/d#501",
             "tooltipText": {"utcTime": "2026-12-05T17:00:00Z", "homeTeamId": 9, "awayTeamId": 42}},
        ]},
    })
}

#[test]
fn the_last_match_stands_in_for_a_squad_that_is_not_shown() {
    let shown_by = |page: &Value, on: &str| extract_squad_snapshot(page, 42, "Example FC", day(on));
    let page = page_without_a_squad();
    let squad = shown_by(&page, "2026-12-10");
    assert!(!squad.complete, "others may be there as well");
    let ids: Vec<Option<i64>> = squad.members.iter().map(|m| m.player_id_fotmob).collect();
    assert_eq!(
        ids,
        (2..=13).map(Some).collect::<Vec<_>>(),
        "1 has left since"
    );
    let third = &squad.members[1];
    assert_eq!(
        (third.player_name.as_str(), third.age, third.shirt_number),
        ("Player 3", 23, Some(33))
    );
    assert_eq!(
        (third.country.as_str(), third.height, &third.positions[..]),
        ("TUR", 0, &["Attacker".to_owned()][..])
    );
    assert!(squad.members[11].positions.is_empty(), "not known for him");

    assert_eq!(shown_by(&page, "2027-01-04").members.len(), 12);
    let a_month_later = shown_by(&page, "2027-01-05");
    assert!(a_month_later.members.is_empty());

    let mut undated = page.clone();
    undated["teamForm"]["42"].as_array_mut().unwrap().pop();
    assert!(shown_by(&undated, "2026-12-10").members.is_empty());

    let mut with_squad = page;
    with_squad["squad"] = squad_payload(11)["squad"].clone();
    let squad = shown_by(&with_squad, "2026-12-10");
    assert!(squad.complete);
    assert_eq!(squad.members[0].player_id_fotmob, Some(100), "no stand-in");
}

#[tokio::test]
async fn whoever_is_in_another_squad_is_not_where_he_played_last() {
    let squad_of = |ids: std::ops::Range<i64>| {
        let mut payload = squad_payload(12);
        let members = payload["squad"]["squad"][0]["members"].as_array_mut();
        for (member, id) in members.unwrap().iter_mut().zip(ids) {
            member["id"] = json!(id);
        }
        payload
    };
    let read = async |others: std::ops::Range<i64>| {
        let script = Script::new(vec![
            (team_page_url(42), vec![page(42, &page_without_a_squad())]),
            (team_page_url(8), vec![page(8, &squad_of(others))]),
        ]);
        let clubs = scraper_over(script, FotmobOptions::default());
        let today = "2026-12-10T12:00:00Z".parse().unwrap();
        let request = ClubsRequest::default();
        let read = clubs.fetch_clubs(&[42, 8], &request, today, None).await;
        let squads = read.unwrap().squad_snapshots.into_iter();
        squads
            .map(|squad| (squad.team_id_fotmob, squad.members.len()))
            .collect::<Vec<_>>()
    };
    assert_eq!(read(100..112).await, [(42, 12), (8, 12)]);
    // Player 13 has joined the other club, then 12 as well.
    assert_eq!(read(13..25).await, [(42, 11), (8, 12)]);
    assert_eq!(read(12..24).await, [(8, 12)], "too few are left");
}

#[test]
fn coach_sections_and_roles_are_excluded() {
    let payload = json!({"squad": {"squad": [
        {"title": "coach", "members": [{"id": 1, "name": "Boss"}]},
        {"title": "Staff", "members": [{"id": 2, "name": "Physio"}]},
        {"title": "midfielders", "members": [
            {"id": 3, "name": "Mid", "role": {"key": "midfielder"}},
            {"id": 4, "name": "Assistant", "role": {"key": "coach"}},
            {"id": 5, "name": "Gaffer", "role": {"key": "", "fallback": "Manager"}},
        ]},
    ]}});
    let members = extract_squad_members(&payload, 42, "Example FC");
    assert_eq!(
        members
            .iter()
            .map(|m| m.player_name.as_str())
            .collect::<Vec<_>>(),
        ["Mid"]
    );
}

#[test]
fn squad_members_dedupe_by_id_then_name() {
    let payload = json!({"squad": {"squad": [{"members": [
        {"id": 1, "name": "A"}, {"id": 1, "name": "A again"}, {"name": "No Id"}, {"name": "no id"},
    ]}]}});
    let members = extract_squad_members(&payload, 42, "Example FC");
    assert_eq!(
        members
            .iter()
            .map(|m| m.player_name.as_str())
            .collect::<Vec<_>>(),
        ["A", "No Id"]
    );
}

#[test]
fn captain_requires_exactly_one_complete_marker() {
    let lineup = |starters: Value, subs: Value| json!({"overview": {"lastLineupStats": {"starters": starters, "subs": subs}}});
    let one = lineup(
        json!([{"id": 9, "name": "Cap", "isCaptain": true, "age": 30, "countryName": "Spain"}]),
        json!([]),
    );
    let captain = extract_captain(&one, 42, "Example FC").unwrap();
    assert_eq!(
        (
            captain.player_id_fotmob,
            captain.age,
            captain.nationality.as_str()
        ),
        (Some(9), 30, "Spain")
    );
    let two = lineup(
        json!([{"id": 9, "name": "Cap", "isCaptain": true}]),
        json!([{"id": 8, "name": "Vice", "isCaptain": true}]),
    );
    assert!(extract_captain(&two, 42, "Example FC").is_none());
    let no_id = lineup(json!([{"name": "Cap", "isCaptain": true}]), json!([]));
    assert!(extract_captain(&no_id, 42, "Example FC").is_none());
    assert!(extract_captain(&json!({}), 42, "Example FC").is_none());
}

#[test]
fn latest_match_page_uses_newest_finished_team_result() {
    let row = |result: &str,
               link: &str,
               time: &str,
               home: i64,
               away: i64,
               home_name: &str,
               away_name: &str| {
        json!({"resultString": result, "linkToMatch": link, "tooltipText": {
            "utcTime": time, "homeTeamId": home, "awayTeamId": away, "homeTeam": home_name, "awayTeam": away_name}})
    };
    let payload = json!({"table": {"teamForm": {"42": [
        row("W", "/matches/old-match/old#100", "2026-09-10T12:00:00Z", 42, 9, "Old Home", "Old Away"),
        row("D", "/matches/new-match/new#200", "2026-09-20T12:00:00Z", 8, 42, "Other FC", "Example FC"),
        row("", "/matches/future-match/future#300", "2026-10-20T12:00:00Z", 42, 7, "", ""),
        row("W", "/matches/unrelated/unrelated#400", "2026-09-25T12:00:00Z", 4, 5, "", ""),
        row("W", "https://evil.example/matches/x/y#500", "2026-09-30T12:00:00Z", 42, 3, "", ""),
        row("W", "/other/path#600", "2026-09-30T12:00:00Z", 42, 3, "", ""),
        row("W", "/matches/no-fragment/z", "2026-09-30T12:00:00Z", 42, 3, "", ""),
    ]}}});
    assert_eq!(
        latest_team_match_page(&payload, 42),
        Some((
            "https://www.fotmob.com/matches/new-match/new".to_owned(),
            Some("Example FC".to_owned())
        ))
    );
    assert_eq!(latest_team_match_page(&payload, 43), None);
}

#[test]
fn match_page_formation_requires_a_named_team_summary() {
    let html = r"<html><script>Éxample FC (4-3-3): hidden fake formation</script><main>
        <p>The lineups are:</p><p>Éxample FC (4-2-3-1): starting players</p>
        <p>Other FC (3-4-3): other players</p></main></html>";
    assert_eq!(
        formation_from_match_page(html, &["Example FC".to_owned()]).as_deref(),
        Some("4-2-3-1")
    );
    assert_eq!(
        formation_from_match_page(html, &["Missing FC".to_owned()]),
        None
    );
}

// ---------------------------------------------------------------------------
// Club fetching
// ---------------------------------------------------------------------------

/// The formation comes from the last match's page when the club's own page
/// lacks it. Nobody opens one in vain.
#[tokio::test]
async fn a_match_page_is_opened_only_for_a_formation_somebody_needs() {
    let club = |members: i64, formation: Value| {
        let mut payload = squad_payload(members);
        payload["overview"]["lastLineupStats"]["formation"] = formation;
        payload["table"] = json!([{"teamForm": {"1": [{
            "resultString": "W", "linkToMatch": "/matches/a-vs-b/x#5",
            "tooltipText": {"utcTime": "2026-08-01T12:00:00Z", "homeTeamId": 1, "awayTeamId": 9,
                            "homeTeam": "Example FC", "awayTeam": "Other FC"},
        }]}}]);
        payload
    };
    let read = async |payload: Value, skip_match_formations: bool| {
        let lineups = "<main><p>The lineups are:</p><p>Example FC (4-3-3): A, B</p></main>";
        let match_page = Response {
            status: 200,
            headers: Default::default(),
            body: lineups.into(),
        };
        let script = Script::new(vec![
            (team_page_url(1), vec![page(1, &payload)]),
            (MATCH_PAGE.to_owned(), vec![Ok(match_page)]),
        ]);
        let request = ClubsRequest {
            skip_match_formations,
            ..ClubsRequest::default()
        };
        let result = scraper_over(script.clone(), FotmobOptions::default())
            .fetch_clubs(&[1], &request, now(), None)
            .await
            .unwrap();
        let squad = result.squad_snapshots.into_iter().next();
        (squad.and_then(|s| s.formation), script.count(MATCH_PAGE))
    };
    const MATCH_PAGE: &str = "https://www.fotmob.com/matches/a-vs-b/x";
    let shape = |text: &str| Some(text.to_owned());
    assert_eq!(
        read(club(11, json!(null)), false).await,
        (shape("4-3-3"), 1)
    );
    assert_eq!(
        read(club(11, json!("3-5-2")), false).await,
        (shape("3-5-2"), 0)
    );
    assert_eq!(read(club(11, json!(null)), true).await, (None, 0));
    assert_eq!(read(club(10, json!(null)), false).await, (None, 0));
}

fn club_payload(id: i64) -> Value {
    let mut payload = squad_payload(12);
    payload["details"]["name"] = json!(format!("Club {id}"));
    payload["transfers"] = json!({"data": {"Players in": [deal(&format!("Signing {id}"), "A", &format!("Club {id}"), "2026-08-01")]}});
    payload["overview"]["lastLineupStats"]["starters"] =
        json!([{"id": 100, "name": "Player 100", "isCaptain": true}]);
    payload
}

/// The page of club `id` with a validator.
fn etag_page(id: i64, etag: &str) -> Outcome {
    page(id, &club_payload(id)).map(|response| Response {
        headers: [("etag".to_owned(), etag.to_owned())].into_iter().collect(),
        ..response
    })
}

fn club_scraper(ids: &[i64], cache_dir: Option<&std::path::Path>) -> (FotmobScraper, Arc<Script>) {
    let script = Script::new(
        ids.iter()
            .map(|id| (team_page_url(*id), vec![page(*id, &club_payload(*id))]))
            .collect(),
    );
    let options = FotmobOptions {
        cache_dir: cache_dir.map(std::path::Path::to_path_buf),
        ..FotmobOptions::default()
    };
    (scraper_over(script.clone(), options), script)
}

#[tokio::test]
async fn clubs_collect_transfers_squads_and_captains_in_request_order() {
    let (scraper, _) = club_scraper(&[3, 1, 2], None);
    let result = scraper
        .fetch_clubs(&[3, 1, 3, 2, 0, -5], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(
        names(&result.transfers),
        ["Signing 3", "Signing 1", "Signing 2"]
    );
    assert_eq!(
        result
            .squad_snapshots
            .iter()
            .map(|s| s.team_id_fotmob)
            .collect::<Vec<_>>(),
        [3, 1, 2]
    );
    assert_eq!(result.captain_updates.len(), 3);
    assert_eq!(result.roster_updates.len(), 36, "12 shirt numbers per club");
    assert!(result.pending_transfers.is_empty());
}

#[tokio::test]
async fn clubs_require_valid_ids() {
    let (scraper, script) = club_scraper(&[1], None);
    let error = scraper
        .fetch_clubs(&[0, -1], &ClubsRequest::default(), now(), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("No FotMob club IDs"), "{error}");
    assert_eq!(script.total(), 0);
}

/// A run over `clubs` clubs (ids from 1) whose pages answer as `answer` says.
fn scraper_answering(
    clubs: i64,
    options: FotmobOptions,
    answer: impl Fn(i64) -> Vec<Outcome>,
) -> (FotmobScraper, Arc<Script>, Vec<i64>) {
    let ids: Vec<i64> = (1..=clubs).collect();
    let script = Script::new(
        ids.iter()
            .map(|id| (team_page_url(*id), answer(*id)))
            .collect(),
    );
    (scraper_over(script.clone(), options), script, ids)
}

#[tokio::test]
async fn a_failed_club_of_a_short_list_aborts_the_scrape() {
    let (scraper, _, ids) = scraper_answering(2, FotmobOptions::default(), |id| match id {
        2 => vec![status(403)],
        _ => vec![page(id, &club_payload(id))],
    });
    let error = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "FotMob club 2 could not be read: the club page returned HTTP 403"
    );
}

#[tokio::test]
async fn a_few_unread_clubs_of_a_full_run_are_named_not_fatal() {
    let (scraper, script, ids) = scraper_answering(40, FotmobOptions::default(), |id| match id {
        7 => vec![status(503)],
        9 => vec![blank_page()],
        _ => vec![page(id, &club_payload(id))],
    });
    let seen = Mutex::new(0);
    let progress = |_: &str, done: usize, _: usize| {
        let mut seen = seen.lock().unwrap();
        *seen = done.max(*seen);
    };
    let result = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), Some(&progress))
        .await
        .unwrap();
    assert_eq!(result.squad_snapshots.len(), 38);
    assert_eq!(
        result.unread_clubs,
        [
            UnreadClub {
                team_id_fotmob: 7,
                exists: true,
                reason: "the club page returned HTTP 503".to_owned(),
            },
            UnreadClub {
                team_id_fotmob: 9,
                exists: true,
                reason: "the page carries no FotMob data".to_owned(),
            },
        ]
    );
    assert_eq!(
        script.count(&team_page_url(7)),
        3,
        "HTTP errors are retried"
    );
    assert_eq!(
        script.count(&team_page_url(9)),
        2,
        "so is a page without data"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        40,
        "unread clubs count as dealt with"
    );
}

#[tokio::test]
async fn too_many_unread_clubs_abort_the_scrape() {
    let every = |nth: i64| {
        move |id: i64| {
            if id % nth == 0 {
                vec![status(500)]
            } else {
                vec![page(id, &club_payload(id))]
            }
        }
    };
    let (scraper, _, ids) = scraper_answering(160, FotmobOptions::default(), every(20));
    let tolerated = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(tolerated.unread_clubs.len(), 8, "one in twenty may fail");

    let (scraper, _, ids) = scraper_answering(40, FotmobOptions::default(), every(10));
    let error = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("FotMob gave no data for 3 of the first ") && error.contains("HTTP 500"),
        "{error}"
    );
}

#[tokio::test]
async fn a_refusing_fotmob_is_not_asked_for_every_club() {
    let (scraper, script, ids) =
        scraper_answering(600, FotmobOptions::default(), |_| vec![status(403)]);
    let error = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("5 of the first 5 clubs"), "{error}");
    assert!(script.total() < 10, "{} requests", script.total());
}

#[tokio::test]
async fn many_clubs_that_are_only_guesses_may_stay_unread() {
    let guesses = ClubsRequest {
        optional_clubs: true,
        ..ClubsRequest::default()
    };
    // "No such club" is an answer, however often it comes first.
    let (scraper, _, ids) = scraper_answering(12, FotmobOptions::default(), |id| {
        if id <= 6 {
            vec![page(id, &Value::Null), page(id, &Value::Null)]
        } else {
            vec![page(id, &club_payload(id))]
        }
    });
    let found = scraper
        .fetch_clubs(&ids, &guesses, now(), None)
        .await
        .unwrap();
    assert_eq!((found.club_pages.len(), found.unread_clubs.len()), (6, 6));
    assert!(found.unread_clubs.iter().all(|club| !club.exists));

    let (scraper, script, ids) =
        scraper_answering(100, FotmobOptions::default(), |_| vec![status(403)]);
    let refused = scraper.fetch_clubs(&ids, &guesses, now(), None).await;
    assert!(matches!(refused, Err(FotmobError::Incomplete(_))));
    assert!(script.total() < 10, "{} requests", script.total());
}

#[tokio::test]
async fn an_unknown_club_is_told_apart_from_one_fotmob_shows_no_data_for() {
    let dir = tempfile::tempdir().unwrap();
    let options = FotmobOptions {
        cache_dir: Some(dir.path().to_path_buf()),
        ..FotmobOptions::default()
    };
    // Club 3 is read once, then its page comes without data. Club 4 has no
    // page and club 5 no data. Club 6 only needs a second look.
    let (scraper, _, ids) = scraper_answering(80, options, |id| match id {
        3 => vec![page(3, &club_payload(3)), page(3, &Value::Null)],
        4 => vec![status(404)],
        5 => vec![page(5, &Value::Null)],
        6 => vec![page(6, &Value::Null), page(6, &club_payload(6))],
        _ => vec![page(id, &club_payload(id))],
    });
    let unread = |result: crate::model::ScrapeResult| -> Vec<(i64, bool)> {
        result
            .unread_clubs
            .iter()
            .map(|club| (club.team_id_fotmob, club.exists))
            .collect()
    };
    let request = ClubsRequest::default();
    let first = scraper
        .fetch_clubs(&ids, &request, now(), None)
        .await
        .unwrap();
    assert_eq!(unread(first), [(4, false), (5, false)]);
    let next_day = now() + chrono::Duration::days(1);
    let second = scraper
        .fetch_clubs(&ids, &request, next_day, None)
        .await
        .unwrap();
    assert_eq!(unread(second), [(3, true), (4, false), (5, false)]);
    let much_later = now() + chrono::Duration::days(40);
    let third = scraper
        .fetch_clubs(&[vec![999], ids].concat(), &request, much_later, None)
        .await;
    // Not seen for a month: the club is gone. No answer at all (999 is not in
    // the script) says nothing about a club.
    assert_eq!(
        unread(third.unwrap()),
        [(3, false), (4, false), (5, false), (999, true)]
    );
}

#[tokio::test]
async fn known_slugs_save_the_redirect() {
    let with_slug = "https://www.fotmob.com/teams/8/squad/club-eight";
    let script = Script::new(vec![(
        with_slug.to_owned(),
        vec![page(8, &club_payload(8))],
    )]);
    let scraper = scraper_over(
        script.clone(),
        FotmobOptions {
            team_slugs: HashMap::from([(8, "club-eight".to_owned())]),
            ..FotmobOptions::default()
        },
    );
    let result = scraper
        .fetch_clubs(&[8], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(script.count(with_slug), 1);
    assert_eq!(result.squad_snapshots[0].source_url, team_page_url(8));
}

#[tokio::test]
async fn club_leagues_come_from_the_clubs_already_read() {
    let dir = tempfile::tempdir().unwrap();
    let options = FotmobOptions {
        cache_dir: Some(dir.path().to_path_buf()),
        ..FotmobOptions::default()
    };
    let (scraper, script, ids) = scraper_answering(3, options, |id| {
        let mut payload = club_payload(id);
        payload["details"]["shortName"] = json!("One");
        payload["details"]["country"] = json!("ENG");
        payload["details"]["gender"] = json!(if id == 2 { "female" } else { "male" });
        payload["table"] = json!([{"data": {"leagueId": 47, "ccode": "ENG",
            "table": {"all": [{"id": 1, "name": "One"}, {"id": 2, "name": "Two"}]}}}]);
        vec![page(id, &payload)]
    });
    let league = |team_id: i64| TeamLeague {
        team_id,
        league_id: 47,
        country: "ENG".to_owned(),
    };
    let scraped = scraper
        .fetch_clubs(&ids[..2], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    let leagues: Vec<_> = scraped.club_pages.iter().map(ClubPage::league).collect();
    assert_eq!(leagues, [Some(league(1)), Some(league(2))]);
    let women: Vec<bool> = scraped.club_pages.iter().map(|page| page.women).collect();
    assert_eq!(women, [false, true]);
    assert_eq!(scraped.club_pages[0].short_name, "One");
    assert_eq!(
        scraped.club_pages[0].tables,
        [PageTable {
            league_id: 47,
            country: "ENG".to_owned(),
            teams: vec![(1, "One".to_owned()), (2, "Two".to_owned())],
        }]
    );
    let asked = scraper.fetch_team_leagues(&[2, 3, 4], now()).await.unwrap();
    assert_eq!(asked, [league(2), league(3)], "club 4 has no page");
    assert_eq!(script.count(&team_page_url(2)), 1, "read from the cache");
}

/// FotMob's list of clubs lacks some that a club has dealt with.
#[tokio::test]
async fn a_club_page_names_the_clubs_it_traded_with() {
    let move_of = |from: (i64, &str), to: (i64, &str), date: &str| {
        json!({"name": "Player", "transferDate": date,
            "fromClubId": from.0, "fromClub": from.1, "toClubId": to.0, "toClub": to.1})
    };
    let own = (7, "Al Taawoun");
    let (scraper, _, _) = scraper_answering(7, FotmobOptions::default(), |id| {
        let mut payload = club_payload(id);
        payload["transfers"] = json!({"data": {
            "Players in": [
                move_of((582_823, "Damac FC"), own, "2019-08-01"),
                move_of((88, "Only A Seller"), own, "2025-08-01"),
                move_of((2, "Free agent"), own, "2026-08-01"),
            ],
            "Players out": [
                move_of(own, (-1, "A village"), "2026-08-01"),
                move_of(own, (99, "Far Away"), "2027-01-01"),
                move_of(own, (582_823, "Damac FC"), "2026-07-01"),
            ],
        }});
        vec![page(id, &payload)]
    });
    let scraped = scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(
        scraped.club_pages[0].partners,
        [
            (88, "Only A Seller".to_owned()),
            (99, "Far Away".to_owned()),
            (582_823, "Damac FC".to_owned())
        ]
    );
}

#[tokio::test]
async fn malformed_club_payload_does_not_abort_other_clubs() {
    // An extractor error on one shifted payload must not kill the whole gather.
    let weird = json!({
        "details": [], "name": 5, "squad": "x", "overview": {"lastLineupStats": []},
        "transfers": {"data": {"Players in": [1, "x", null, {"name": "Ok", "fromClub": "A", "toClub": "B", "transferDate": "2026-08-01"}]}},
    });
    let script = Script::new(vec![
        (team_page_url(1), vec![page(1, &club_payload(1))]),
        (team_page_url(2), vec![page(2, &weird)]),
    ]);
    let scraper = scraper_over(script, FotmobOptions::default());
    let result = scraper
        .fetch_clubs(&[1, 2], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(names(&result.transfers), ["Signing 1", "Ok"]);
    assert_eq!(
        result.squad_snapshots.len(),
        1,
        "the malformed club has no complete squad"
    );
}

#[tokio::test]
async fn fresh_cache_needs_no_network_and_stale_cache_revalidates() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new(vec![(
        team_page_url(7),
        vec![etag_page(7, "\"v1\""), status(304)],
    )]);
    let scraper = scraper_over(
        script.clone(),
        FotmobOptions {
            cache_dir: Some(dir.path().to_path_buf()),
            ..FotmobOptions::default()
        },
    );

    let first = scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(script.total(), 1);

    let soon = now() + chrono::Duration::hours(5);
    let cached = scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), soon, None)
        .await
        .unwrap();
    assert_eq!(script.total(), 1, "served from the fresh cache");
    assert_eq!(cached, first);

    let later = now() + chrono::Duration::hours(7);
    let revalidated = scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), later, None)
        .await
        .unwrap();
    assert_eq!(script.total(), 2);
    assert_eq!(revalidated, first, "304 reuses the cached payload");
    let conditional = script.requests.lock().unwrap()[1].clone();
    assert!(
        conditional
            .headers
            .iter()
            .any(|(k, v)| k == "If-None-Match" && v == "\"v1\""),
        "{:?}",
        conditional.headers
    );

    // The 304 refreshed the timestamp: fresh again an hour later, no new request.
    scraper
        .fetch_clubs(
            &[7],
            &ClubsRequest::default(),
            later + chrono::Duration::hours(1),
            None,
        )
        .await
        .unwrap();
    assert_eq!(script.total(), 2);
}

#[tokio::test]
async fn stale_cache_is_never_used_after_retry_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new(vec![(
        team_page_url(7),
        vec![etag_page(7, "\"v1\""), status(503)],
    )]);
    let scraper = scraper_over(
        script,
        FotmobOptions {
            cache_dir: Some(dir.path().to_path_buf()),
            ..FotmobOptions::default()
        },
    );
    scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    let later = now() + chrono::Duration::hours(7);
    let error = scraper
        .fetch_clubs(&[7], &ClubsRequest::default(), later, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("HTTP 503"), "{error}");
}

#[tokio::test]
async fn cache_directory_is_caller_supplied_and_populated() {
    let dir = tempfile::tempdir().unwrap();
    let (scraper, _) = club_scraper(&[4, 5], Some(&dir.path().join("nested/cache")));
    scraper
        .fetch_clubs(&[4, 5], &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(dir.path().join("nested/cache"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["4.json", "5.json"]);
}

#[tokio::test]
async fn progress_reports_every_club() {
    let (scraper, _) = club_scraper(&[1, 2], None);
    let seen = Mutex::new(Vec::new());
    let progress = |message: &str, index: usize, total: usize| {
        seen.lock()
            .unwrap()
            .push((message.to_owned(), index, total))
    };
    scraper
        .fetch_clubs(&[1, 2], &ClubsRequest::default(), now(), Some(&progress))
        .await
        .unwrap();
    let mut seen = seen.into_inner().unwrap();
    seen.sort_by_key(|entry| entry.1);
    assert_eq!(
        seen.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>(),
        [(1, 2), (2, 2)]
    );
    assert!(seen[0].0.starts_with("FotMob squads — "), "{}", seen[0].0);
    assert!(!seen[0].0.contains("1/2"), "{}", seen[0].0);
}

#[tokio::test]
async fn club_fetching_bounds_concurrency() {
    struct Gauge {
        current: AtomicUsize,
        peak: AtomicUsize,
    }
    impl Transport for Gauge {
        fn execute<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Outcome> {
            Box::pin(async move {
                let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                self.current.fetch_sub(1, Ordering::SeqCst);
                let id: i64 = request.url.split('/').nth(4).unwrap().parse().unwrap();
                page(id, &club_payload(id))
            })
        }
    }
    let gauge = Arc::new(Gauge {
        current: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let http = HttpClient::builder()
        .transport(gauge.clone())
        .default_concurrency(64)
        .skip_sleeps(true)
        .build()
        .unwrap();
    let scraper = FotmobScraper::new(
        http,
        FotmobOptions {
            club_concurrency: 2,
            club_cooldown: Duration::ZERO,
            ..FotmobOptions::default()
        },
    );
    let ids: Vec<i64> = (1..=8).collect();
    let result = scraper
        .fetch_clubs(&ids, &ClubsRequest::default(), now(), None)
        .await
        .unwrap();
    assert_eq!(gauge.peak.load(Ordering::SeqCst), 2);
    let order: Vec<i64> = result
        .squad_snapshots
        .iter()
        .map(|s| s.team_id_fotmob)
        .collect();
    assert_eq!(order, ids);
}

#[tokio::test]
async fn cancellation_stops_a_club_scrape() {
    let (scraper, _) = club_scraper(&[1, 2], None);
    scraper.http.cancel_token().cancel();
    let error = scraper
        .fetch_clubs(&[1, 2], &ClubsRequest::default(), now(), None)
        .await
        .unwrap_err();
    assert!(matches!(error, FotmobError::Cancelled), "{error}");
}

// ---------------------------------------------------------------------------
// merge_transfers
// ---------------------------------------------------------------------------

fn transfer(name: &str, from: &str, to: &str, date: &str) -> Transfer {
    Transfer {
        player_name: name.to_owned(),
        from_club: from.to_owned(),
        to_club: to.to_owned(),
        date: date.to_owned(),
        ..Transfer::default()
    }
}

#[test]
fn merge_normalizes_diacritics_and_enriches_duplicate() {
    let first = transfer("Kylian Mbappé", "Paris SG", "Real Madrid", "2026-07-01");
    let second = Transfer {
        position: "CF".into(),
        market_value: 180_000_000,
        ..transfer(
            "Kylian Mbappe",
            "Paris SG",
            "Real Madrid",
            "2026-07-01T10:00:00Z",
        )
    };
    let merged = merge_transfers(vec![first, second]);
    assert_eq!(merged.len(), 1);
    assert_eq!(
        (merged[0].position.as_str(), merged[0].market_value),
        ("CF", 180_000_000)
    );
    assert_eq!(merged[0].date, "2026-07-01T10:00:00Z");
}

#[test]
fn merge_preserves_distinct_same_day_lifecycle_events() {
    let returned = Transfer {
        transfer_type: TransferType::EndOfLoan,
        ..transfer("Player", "Loan Club", "Parent Club", "2026-07-01")
    };
    let loaned = Transfer {
        transfer_type: TransferType::Loan,
        is_loan: true,
        ..transfer("Player", "Loan Club", "Parent Club", "2026-07-01T12:00:00Z")
    };
    assert_eq!(merge_transfers(vec![returned, loaned]).len(), 2);
}

#[test]
fn merge_reconciles_club_id_and_name_only_duplicates() {
    let with_ids = Transfer {
        from_club_id_fotmob: Some(9847),
        to_club_id_fotmob: Some(9885),
        from_club_full_name: "Paris Saint-Germain".into(),
        ..transfer("Player", "PSG", "Juventus", "2026-08-02T18:40:10Z")
    };
    let names_only = Transfer {
        transfer_type: TransferType::Loan,
        is_loan: true,
        ..transfer(
            "Player",
            "Paris Saint-Germain",
            "Juventus",
            "2026-08-02T18:40:10Z",
        )
    };
    let merged = merge_transfers(vec![with_ids, names_only]);
    assert_eq!(merged.len(), 1);
    assert_eq!(
        (merged[0].transfer_type, merged[0].is_loan),
        (TransferType::Loan, true)
    );
}

#[test]
fn merge_keeps_same_name_players_with_different_ids_and_enriches_unique_ones() {
    let with_id = |id| Transfer {
        player_id_fotmob: Some(id),
        ..transfer("Alex Smith", "Club A", "Club B", "2026-07-01")
    };
    assert_eq!(merge_transfers(vec![with_id(101), with_id(202)]).len(), 2);

    let identified = Transfer {
        player_id_fotmob: Some(823_274),
        ..transfer("Randal Kolo Muani", "PSG", "Juventus", "2026-08-02")
    };
    let names_only = transfer("Randal Kolo Muani", "PSG", "Juventus", "2026-08-02");
    let merged = merge_transfers(vec![names_only, identified]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].player_id_fotmob, Some(823_274));
}

#[test]
fn merge_upgrades_transfermarkt_ids_from_either_side() {
    // `merge_transfers` copies them from either side (as does reconcile's own merge).
    let bare = transfer("P", "A", "B", "2026-07-01");
    let rich = Transfer {
        player_id_transfermarkt: Some(5),
        transfer_id_transfermarkt: Some(6),
        ..transfer("P", "A", "B", "2026-07-01")
    };
    let merged = merge_transfers(vec![bare, rich]);
    assert_eq!(
        (
            merged[0].player_id_transfermarkt,
            merged[0].transfer_id_transfermarkt
        ),
        (Some(5), Some(6))
    );
}
