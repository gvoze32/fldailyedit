//! Pure FotMob payload parsers: feed items, team payloads (transfers, squads,
//! last lineup, captain) and match-page formations. No I/O, no clocks.
//!
//! Every accessor is lenient: a malformed field degrades to "missing" and
//! never aborts the batch (a shifted payload never kills the whole club
//! gather).

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use scraper::{Html, Node};
use serde_json::Value;

use super::page::team_page_url;
use crate::dates::{parse_iso_date, parse_iso_datetime};
use crate::lenient::{
    display_str, int_or_zero, is_truthy, lenient_int, non_negative_u32, optional_positive_int,
    str_or_empty, trimmed,
};
use crate::model::{
    CaptainUpdate, ClubPage, PageTable, SquadMember, SquadSnapshot, Transfer, TransferType,
};

/// Fewer players are no squad.
pub(crate) const MIN_SQUAD_MEMBERS: usize = 11;
/// For so long the last match tells who is at a club.
const LINEUP_DAYS: i64 = 30;

/// Canonical team name of a team payload (`details.name`, `name`, else `fallback`).
pub(crate) fn payload_team_name(data: &Value, fallback: &str) -> String {
    for value in [
        data.get("details").and_then(|d| d.get("name")),
        data.get("name"),
    ] {
        if let Some(value) = value.filter(|v| is_truthy(v)) {
            return display_str(value).trim().to_owned();
        }
    }
    fallback.trim().to_owned()
}

// ---------------------------------------------------------------------------
// Feed / club-transfer items
// ---------------------------------------------------------------------------

/// Parse one raw FotMob transfer item. `None` for contract extensions and
/// items without a player or any club.
pub(crate) fn parse_fotmob_item(item: &Value) -> Option<Transfer> {
    let item = item.as_object().map(|_| item)?;
    if is_truthy(item.get("contractExtension").unwrap_or(&Value::Null)) {
        return None;
    }
    let player_name = trimmed(item.get("name"));
    let mut from_club = trimmed(item.get("fromClub"));
    let mut to_club = trimmed(item.get("toClub"));
    if player_name.is_empty() || (from_club.is_empty() && to_club.is_empty()) {
        return None;
    }
    if from_club.is_empty() || fl_text::is_non_club(&from_club) {
        from_club = "Free Agent".to_owned();
    }
    if to_club.is_empty() || fl_text::is_non_club(&to_club) {
        to_club = "Free Agent".to_owned();
    }

    let position = match item.get("position") {
        Some(Value::Object(object)) => trimmed(object.get("label")).to_uppercase(),
        Some(Value::String(text)) => text.trim().to_uppercase(),
        _ => String::new(),
    };

    let mut is_loan = is_truthy(item.get("onLoan").unwrap_or(&Value::Null));
    let mut fee_text = String::new();
    match item.get("fee") {
        Some(Value::Object(fee)) => {
            fee_text = str_or_empty(fee.get("feeText"));
            if let Some(value) = fee.get("value").filter(|v| is_truthy(v)) {
                fee_text = match value {
                    Value::Number(number) => format_euro(number),
                    other => display_str(other),
                };
            }
        }
        Some(Value::String(text)) => fee_text.clone_from(text),
        _ => {}
    }

    let fee_lower = fee_text.to_lowercase();
    let transfer_type = if fee_lower.contains("end of loan")
        || fee_lower.contains("return")
        || fee_lower.contains("back from loan")
    {
        is_loan = false;
        TransferType::EndOfLoan
    } else if is_loan || fee_lower.contains("loan") {
        is_loan = true;
        TransferType::Loan
    } else if fee_lower.contains("free") || from_club == "Free Agent" || to_club == "Free Agent" {
        TransferType::FreeTransfer
    } else {
        TransferType::Transfer
    };

    // "Free agent" has a club id too (2). It must not end up beside the name
    // of the club another source tells.
    let club_id = |key: &str, club: &str| {
        item.get(key)
            .and_then(lenient_int)
            .filter(|_| club != "Free Agent")
    };
    let from_club_id_fotmob = club_id("fromClubId", &from_club);
    let to_club_id_fotmob = club_id("toClubId", &to_club);
    let from_club_full = non_empty_or(item.get("fromClubFullName"), &from_club);
    let to_club_full = non_empty_or(item.get("toClubFullName"), &to_club);
    let date = str_or_empty(item.get("transferDate"));
    let mut starts = str_or_empty(item.get("fromDate"));
    if parse_iso_date(&starts).is_none_or(|day| parse_iso_date(&date).is_none_or(|d| day <= d)) {
        starts.clear();
    }
    // Of other deals it is the end of the contract.
    let mut ends = str_or_empty(item.get("toDate"));
    if !is_loan || parse_iso_date(&ends).is_none() {
        ends.clear();
    }
    Some(Transfer {
        player_name,
        from_club,
        to_club,
        date,
        starts,
        ends,
        transfer_type,
        fee: fee_text,
        position,
        is_loan,
        market_value: int_or_zero(item.get("marketValue")),
        from_club_id_fotmob,
        to_club_id_fotmob,
        from_club_full_name: from_club_full,
        to_club_full_name: to_club_full,
        player_id_fotmob: optional_positive_int(item.get("playerId")),
        ..Transfer::default()
    })
}

fn non_empty_or(value: Option<&Value>, fallback: &str) -> String {
    let text = str_or_empty(value);
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}

/// `f"€{value:,.0f}"`.
fn format_euro(number: &serde_json::Number) -> String {
    let rounded = number
        .as_f64()
        .map_or_else(|| number.to_string(), |float| format!("{float:.0}"));
    let (sign, digits) = match rounded.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", rounded.as_str()),
    };
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    // Tiny negatives print as "-0" as well.
    format!("€{sign}{grouped}")
}

/// Where a provider event falls relative to a scrape window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Inside the window: applied.
    Keep,
    /// Not yet effective (future-dated) or undated inside a bounded window:
    /// never applied, but reported.
    Pending,
    /// Effective before the window or after a closed past window.
    Drop,
}

/// Classify a dated event against `[start, end]` as of `today` (UTC). A deal
/// belongs to every window from its announcement until it starts.
pub fn window_disposition(
    transfer: &Transfer,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    today: NaiveDate,
) -> Disposition {
    let Some(date) = parse_iso_date(&transfer.date) else {
        return if start.is_some() || end.is_some() {
            Disposition::Pending
        } else {
            Disposition::Keep
        };
    };
    let effective = parse_iso_date(transfer.effective_date()).unwrap_or(date);
    if date > today {
        Disposition::Pending
    } else if end.is_some_and(|e| date > e) || start.is_some_and(|s| effective < s) {
        Disposition::Drop
    } else {
        Disposition::Keep
    }
}

/// Transfers of a team payload (`transfers.data["Players in"|"Players out"]`),
/// split into applied events and pending ones.
pub(crate) fn extract_transfers_from_team_data(
    data: &Value,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    today: NaiveDate,
) -> (Vec<Transfer>, Vec<Transfer>) {
    let mut kept = Vec::new();
    let mut pending = Vec::new();
    for transfer in listed_transfers(data) {
        match window_disposition(&transfer, start, end, today) {
            Disposition::Keep => kept.push(transfer),
            Disposition::Pending => pending.push(transfer),
            Disposition::Drop => {}
        }
    }
    (kept, pending)
}

fn listed_transfers(data: &Value) -> impl Iterator<Item = Transfer> {
    let groups = data.get("transfers").and_then(|t| t.get("data"));
    ["Players in", "Players out"]
        .into_iter()
        .filter_map(move |category| groups?.get(category)?.as_array())
        .flatten()
        .filter_map(parse_fotmob_item)
}

// ---------------------------------------------------------------------------
// Squads
// ---------------------------------------------------------------------------

/// Every position FotMob lists, the usual one first; its broad role label
/// when it lists none.
fn squad_positions(raw_member: &Value) -> Vec<String> {
    let mut positions: Vec<String> = match raw_member.get("positionIdsDesc") {
        Some(Value::String(text)) => text.split(',').map(|p| p.trim().to_uppercase()).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|p| str_or_empty(Some(p)).trim().to_uppercase())
            .collect(),
        _ => Vec::new(),
    };
    positions.retain(|position| !position.is_empty());
    if positions.is_empty()
        && let Some(role @ Value::Object(_)) = raw_member.get("role")
    {
        positions.extend(Some(trimmed(role.get("fallback"))).filter(|role| !role.is_empty()));
    }
    positions
}

fn member_identity(player_id: Option<i64>, name: &str) -> (bool, i64, String) {
    match player_id {
        Some(id) => (true, id, String::new()),
        None => (false, 0, fl_text::casefold(name)),
    }
}

fn squad_sections(data: &Value) -> &[Value] {
    data.get("squad")
        .and_then(|squad| squad.get("squad"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn shirt_number(raw_member: &Value) -> Option<u32> {
    let shirt = raw_member
        .get("shirtNumber")
        .filter(|v| !matches!(v, Value::Null) && **v != Value::String(String::new()))?;
    let parsed = lenient_int(shirt).unwrap_or(0);
    (1..=99).contains(&parsed).then(|| non_negative_u32(parsed))
}

/// Deduplicated current-squad members (coaches/staff excluded). Empty when the
/// team name is blank.
pub(crate) fn extract_squad_members(
    data: &Value,
    team_id: i64,
    team_name: &str,
) -> Vec<SquadMember> {
    if team_name.trim().is_empty() {
        tracing::warn!("Skipping squad sync for FotMob team {team_id} without a team name");
        return Vec::new();
    }
    let mut members = Vec::new();
    let mut seen: HashSet<(bool, i64, String)> = HashSet::new();
    for section in squad_sections(data) {
        if !section.is_object() {
            continue;
        }
        let title = {
            let title = str_or_empty(section.get("title"));
            if title.is_empty() {
                str_or_empty(section.get("name"))
            } else {
                title
            }
        };
        if matches!(
            fl_text::casefold(title.trim()).as_str(),
            "coach" | "coaches" | "manager" | "managers" | "staff"
        ) {
            continue;
        }
        let Some(raw_members) = section.get("members").and_then(Value::as_array) else {
            continue;
        };
        for raw_member in raw_members {
            if !raw_member.is_object() {
                continue;
            }
            let name = trimmed(raw_member.get("name"));
            if name.is_empty() {
                continue;
            }
            if let Some(role @ Value::Object(_)) = raw_member.get("role") {
                let key = str_or_empty(role.get("key"));
                let role_name = if key.is_empty() {
                    str_or_empty(role.get("fallback"))
                } else {
                    key
                };
                if matches!(
                    fl_text::casefold(role_name.trim()).as_str(),
                    "coach" | "manager"
                ) {
                    continue;
                }
            }
            let player_id = optional_positive_int(raw_member.get("id"));
            if !seen.insert(member_identity(player_id, &name)) {
                continue;
            }
            let positions = squad_positions(raw_member);
            members.push(SquadMember {
                player_name: name,
                player_id_fotmob: player_id,
                position: positions.first().cloned().unwrap_or_default(),
                positions,
                nationality: trimmed(raw_member.get("countryName")),
                country: trimmed(raw_member.get("ccode")),
                height: non_negative_u32(int_or_zero(raw_member.get("height"))),
                age: non_negative_u32(int_or_zero(raw_member.get("age"))),
                shirt_number: shirt_number(raw_member),
            });
        }
    }
    members
}

/// `\d+(-\d+){2,3}` not embedded in a longer digit run (the regex crate has
/// no lookaround, so the boundaries are checked by hand).
pub(crate) fn formation_label(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let bytes = text.as_bytes();
    let digits_from = |mut at: usize| {
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        (at > start).then_some(at)
    };
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() || (start > 0 && bytes[start - 1].is_ascii_digit()) {
            continue;
        }
        let Some(mut end) = digits_from(start) else {
            continue;
        };
        let mut groups = 0;
        while groups < 3 && bytes.get(end) == Some(&b'-') {
            let Some(next) = digits_from(end + 1) else {
                break;
            };
            end = next;
            groups += 1;
        }
        if groups >= 2 {
            return Some(text[start..end].to_owned());
        }
    }
    None
}

/// The players of the club's last match, and those who missed it injured or
/// suspended. Nobody once it is a while ago, and nobody who has left since.
fn last_lineup_members(data: &Value, team_id: i64, today: NaiveDate) -> Vec<SquadMember> {
    let lineup = data.get("overview").and_then(|o| o.get("lastLineupStats"));
    let last_match = lineup
        .and_then(|lineup| lineup.get("lastMatch"))
        .and_then(|last| optional_positive_int(last.get("matchId")));
    let played_on = finished_matches(data, team_id)
        .into_iter()
        .find(|played| Some(played.match_id) == last_match)
        .map(|played| played.played_at.date_naive());
    let Some(played_on) = played_on.filter(|day| (today - *day).num_days() <= LINEUP_DAYS) else {
        return Vec::new();
    };
    let mut seen: HashSet<i64> = listed_transfers(data)
        .filter(|deal| deal.from_club_id_fotmob == Some(team_id))
        .filter(|deal| parse_iso_date(deal.effective_date()).is_none_or(|day| day >= played_on))
        .filter_map(|deal| deal.player_id_fotmob)
        .collect();
    ["starters", "subs", "unavailable"]
        .into_iter()
        .filter_map(|group| lineup?.get(group)?.as_array())
        .flatten()
        .filter_map(|raw| {
            let player_id = optional_positive_int(raw.get("id"))?;
            let player_name = trimmed(raw.get("name"));
            if player_name.is_empty() || !seen.insert(player_id) {
                return None;
            }
            let line = raw.get("usualPlayingPositionId").and_then(lenient_int);
            let position = match line {
                Some(0) => "Keeper",
                Some(1) => "Defender",
                Some(2) => "Midfielder",
                Some(3) => "Attacker",
                _ => "",
            };
            Some(SquadMember {
                player_name,
                player_id_fotmob: Some(player_id),
                position: position.to_owned(),
                positions: Some(position.to_owned())
                    .filter(|position| !position.is_empty())
                    .into_iter()
                    .collect(),
                nationality: trimmed(raw.get("countryName")),
                country: trimmed(raw.get("countryCode")),
                height: 0,
                age: non_negative_u32(int_or_zero(raw.get("age"))),
                shirt_number: shirt_number(raw),
            })
        })
        .collect()
}

/// The club's current squad as FotMob shows it, else who played last.
pub(crate) fn extract_squad_snapshot(
    data: &Value,
    team_id: i64,
    team_name: &str,
    today: NaiveDate,
) -> SquadSnapshot {
    let mut members = extract_squad_members(data, team_id, team_name);
    let complete = members.len() >= MIN_SQUAD_MEMBERS;
    if !complete && !team_name.trim().is_empty() {
        let played = last_lineup_members(data, team_id, today);
        if played.len() > members.len() {
            members = played;
        }
    }
    let formation = data
        .get("overview")
        .and_then(|o| o.get("lastLineupStats"))
        .and_then(|l| l.get("formation"))
        .and_then(formation_label);
    let source_url = team_page_url(team_id);
    let primary_league_id = data
        .get("details")
        .and_then(|d| d.get("primaryLeagueId"))
        .and_then(lenient_int)
        .filter(|id| *id > 0);
    SquadSnapshot {
        club_name: team_name.trim().to_owned(),
        team_id_fotmob: team_id,
        complete,
        members,
        formation_source_url: if formation.is_some() {
            source_url.clone()
        } else {
            String::new()
        },
        source_url,
        primary_league_id,
        formation,
    }
}

/// What the page says about the club itself.
pub(crate) fn extract_club_page(data: &Value, team_id: i64, team_name: &str) -> ClubPage {
    let details = data.get("details");
    let text = |key: &str| trimmed(details.and_then(|d| d.get(key)));
    let tables = data
        .get("leagueTables")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|table| {
            Some(PageTable {
                league_id: optional_positive_int(table.get("leagueId"))?,
                country: trimmed(table.get("country")),
                teams: table
                    .get("teams")?
                    .as_array()?
                    .iter()
                    .filter_map(|team| {
                        Some((optional_positive_int(team.get(0))?, trimmed(team.get(1))))
                    })
                    .collect(),
            })
        })
        .collect();
    let partners: BTreeMap<i64, String> = listed_transfers(data)
        .flat_map(|deal| {
            [
                (deal.from_club_id_fotmob, deal.from_club),
                (deal.to_club_id_fotmob, deal.to_club),
            ]
        })
        .filter_map(|(id, name)| Some((id.filter(|id| *id > 0 && *id != team_id)?, name)))
        .collect();
    ClubPage {
        team_id_fotmob: team_id,
        name: team_name.trim().to_owned(),
        short_name: text("shortName"),
        country: text("country"),
        women: text("gender").eq_ignore_ascii_case("female"),
        league_id: optional_positive_int(details.and_then(|d| d.get("primaryLeagueId"))),
        tables,
        partners: partners.into_iter().collect(),
    }
}

/// Shirt-number observations for squad members that carry a valid number.
pub(crate) fn shirt_number_updates(
    members: &[SquadMember],
    team_id: i64,
    team_name: &str,
) -> Vec<Transfer> {
    let source_url = team_page_url(team_id);
    members
        .iter()
        .filter(|member| member.shirt_number.is_some())
        .map(|member| Transfer {
            player_name: member.player_name.clone(),
            from_club: team_name.to_owned(),
            to_club: team_name.to_owned(),
            transfer_type: TransferType::ShirtNumberUpdate,
            shirt_number: member.shirt_number,
            position: member.position.clone(),
            age: member.age,
            nationality: member.nationality.clone(),
            from_club_id_fotmob: Some(team_id),
            to_club_id_fotmob: Some(team_id),
            from_club_full_name: team_name.to_owned(),
            to_club_full_name: team_name.to_owned(),
            player_id_fotmob: member.player_id_fotmob,
            source_urls: vec![source_url.clone()],
            proof_urls: vec![source_url.clone()],
            ..Transfer::default()
        })
        .collect()
}

/// The single captain marker of the latest lineup; ambiguous or incomplete
/// markers yield nothing.
pub(crate) fn extract_captain(
    data: &Value,
    team_id: i64,
    team_name: &str,
) -> Option<CaptainUpdate> {
    let last_lineup = data.get("overview")?.get("lastLineupStats")?;
    last_lineup.as_object()?;
    let mut candidates = Vec::new();
    for group in ["starters", "subs"] {
        if let Some(members) = last_lineup.get(group).and_then(Value::as_array) {
            candidates.extend(
                members
                    .iter()
                    .filter(|m| m.is_object() && m.get("isCaptain") == Some(&Value::Bool(true))),
            );
        }
    }
    let label = if team_name.is_empty() {
        team_id.to_string()
    } else {
        team_name.to_owned()
    };
    if candidates.len() != 1 {
        if !candidates.is_empty() {
            tracing::warn!(
                "Skipping ambiguous captain data for {label} ({team_id}): {} markers",
                candidates.len()
            );
        }
        return None;
    }
    let member = candidates[0];
    let player_name = trimmed(member.get("name"));
    let player_id = optional_positive_int(member.get("id"));
    if player_name.is_empty() || player_id.is_none() {
        tracing::warn!("Skipping incomplete captain data for {label} ({team_id})");
        return None;
    }
    Some(CaptainUpdate {
        club_name: team_name.trim().to_owned(),
        team_id_fotmob: team_id,
        player_name,
        player_id_fotmob: player_id,
        age: non_negative_u32(int_or_zero(member.get("age"))),
        nationality: trimmed(member.get("countryName")),
        source: "fotmob".to_owned(),
        source_url: team_page_url(team_id),
    })
}

// ---------------------------------------------------------------------------
// Match page formation
// ---------------------------------------------------------------------------

struct UrlParts<'a> {
    netloc: &'a str,
    path: &'a str,
    fragment: &'a str,
}

/// Minimal `urllib.parse.urlsplit` for the fields the match-link filter needs.
fn split_url(link: &str) -> UrlParts<'_> {
    let (rest, fragment) = link.split_once('#').unwrap_or((link, ""));
    let rest = rest.split_once('?').map_or(rest, |(before, _)| before);
    let after_scheme = match rest.split_once(':') {
        Some((scheme, tail))
            if scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
        {
            tail
        }
        _ => rest,
    };
    match after_scheme.strip_prefix("//") {
        Some(authority) => {
            let split = authority.find('/').unwrap_or(authority.len());
            UrlParts {
                netloc: &authority[..split],
                path: &authority[split..],
                fragment,
            }
        }
        None => UrlParts {
            netloc: "",
            path: after_scheme,
            fragment,
        },
    }
}

fn netloc_hostname(netloc: &str) -> String {
    let host_port = netloc.rsplit_once('@').map_or(netloc, |(_, host)| host);
    let host = match host_port.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host_port.split(':').next().unwrap_or_default(),
    };
    host.to_lowercase()
}

struct FinishedMatch {
    played_at: DateTime<Utc>,
    match_id: i64,
    url: String,
    /// FotMob's label for the team in that match.
    label: Option<String>,
}

/// The team's latest finished matches (`teamForm` rows).
fn finished_matches(data: &Value, team_id: i64) -> Vec<FinishedMatch> {
    fn visit(value: &Value, team_id: i64, out: &mut Vec<FinishedMatch>) {
        match value {
            Value::Object(map) => {
                if let Some(rows) = map
                    .get("teamForm")
                    .and_then(|forms| forms.get(team_id.to_string()))
                    .and_then(Value::as_array)
                {
                    out.extend(rows.iter().filter_map(|row| finished(row, team_id)));
                }
                for nested in map.values() {
                    visit(nested, team_id, out);
                }
            }
            Value::Array(items) => {
                for nested in items {
                    visit(nested, team_id, out);
                }
            }
            _ => {}
        }
    }
    fn finished(row: &Value, team_id: i64) -> Option<FinishedMatch> {
        let tooltip = row.get("tooltipText").filter(|t| t.is_object())?;
        let home = optional_positive_int(tooltip.get("homeTeamId"));
        let away = optional_positive_int(tooltip.get("awayTeamId"));
        if home != Some(team_id) && away != Some(team_id) {
            return None;
        }
        if !matches!(
            str_or_empty(row.get("resultString"))
                .to_uppercase()
                .as_str(),
            "W" | "D" | "L"
        ) {
            return None;
        }
        let played_at = parse_iso_datetime(&str_or_empty(tooltip.get("utcTime")))?;
        let link = trimmed(row.get("linkToMatch"));
        if link.is_empty() {
            return None;
        }
        let parts = split_url(&link);
        let foreign_host = !parts.netloc.is_empty()
            && !matches!(
                netloc_hostname(parts.netloc).as_str(),
                "fotmob.com" | "www.fotmob.com"
            );
        if foreign_host
            || !parts.path.starts_with("/matches/")
            || parts.fragment.is_empty()
            || !parts.fragment.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let label = if home == Some(team_id) {
            tooltip.get("homeTeam")
        } else {
            tooltip.get("awayTeam")
        };
        Some(FinishedMatch {
            played_at,
            match_id: parts.fragment.parse().ok()?,
            url: format!("https://www.fotmob.com{}", parts.path),
            label: label
                .filter(|l| is_truthy(l))
                .map(|l| display_str(l).trim().to_owned()),
        })
    }

    let mut matches = Vec::new();
    visit(data, team_id, &mut matches);
    matches
}

/// The page of the team's latest finished match, as
/// `(absolute page url, FotMob's label for this team in that match)`.
pub(crate) fn latest_team_match_page(
    data: &Value,
    team_id: i64,
) -> Option<(String, Option<String>)> {
    finished_matches(data, team_id)
        .into_iter()
        .max_by(|a, b| (a.played_at, a.match_id, &a.url).cmp(&(b.played_at, b.match_id, &b.url)))
        .map(|latest| (latest.url, latest.label))
}

/// Visible text of a rendered page (script/style/noscript removed), pieces
/// trimmed and joined with single spaces.
fn visible_text(html: &str) -> String {
    let document = Html::parse_document(html);
    let mut parts: Vec<&str> = Vec::new();
    for node in document.tree.nodes() {
        let Node::Text(text) = node.value() else {
            continue;
        };
        let hidden = node.ancestors().any(|ancestor| {
            matches!(ancestor.value(), Node::Element(element) if matches!(element.name(), "script" | "style" | "noscript"))
        });
        let trimmed = text.trim();
        if !hidden && !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    parts.join(" ")
}

static FORMATION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<team>[^:.;]{1,100}?)\s*\((?P<formation>\d+(?:-\d+){2,3})\)\s*:")
        .expect("static regex")
});

/// The named team's formation from FotMob's rendered match summary
/// ("Team Name (4-3-3):").
pub(crate) fn formation_from_match_page(html: &str, team_names: &[String]) -> Option<String> {
    let pattern = &*FORMATION_LINE;
    let known: HashSet<String> = team_names
        .iter()
        .filter(|name| !name.trim().is_empty())
        .map(|name| fl_text::alnum_key(name))
        .collect();
    let text = visible_text(html);
    pattern
        .captures_iter(&text)
        .find(|caps| known.contains(&fl_text::alnum_key(caps["team"].trim())))
        .map(|caps| caps["formation"].to_owned())
}
