//! FotMob's public pages: their addresses and the data they embed.
//!
//! FotMob answers its JSON API (`/api/...`) only for its own site, so clubs
//! and leagues are read from the pages anyone can open. Every page embeds the
//! data it was rendered from, in the shape the API used to return. A club's
//! tabs (overview, squad, transfers, ...) all embed the same data; the squad
//! tab is the smallest page.

use serde_json::{Map, Value, json};

use super::{DEFAULT_HEADERS, FotmobError, map_http};
use crate::http::{HttpClient, Request, RetryPolicy};
use crate::next_data::page_props;

/// What tells a request for a page from one for data (on top of the default
/// headers).
pub(crate) const PAGE_HEADERS: [(&str, &str); 1] = [("Accept", "text/html,application/xhtml+xml")];

/// Time allowed for one page (they are large and rendered on request).
pub(crate) const PAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A club's page, as shown in reports. FotMob redirects it to the address
/// that carries the club's name.
pub fn team_page_url(team_id: i64) -> String {
    format!("https://www.fotmob.com/teams/{team_id}/squad")
}

/// The address to download a club's page from: with its `slug` FotMob answers
/// directly, without one it redirects first.
pub(crate) fn team_download_url(team_id: i64, slug: Option<&str>) -> String {
    match slug.filter(|slug| !slug.is_empty()) {
        Some(slug) => format!("{}/{slug}", team_page_url(team_id)),
        None => team_page_url(team_id),
    }
}

/// A league's page.
pub fn league_page_url(league_id: i64) -> String {
    format!("https://www.fotmob.com/leagues/{league_id}/overview")
}

/// Why a page gave no data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PageError {
    /// FotMob answered that it has nothing under this id (any more).
    #[error("FotMob has no such page")]
    NotFound,
    /// A page without the expected data: a challenge, or a new page layout.
    #[error("the page carries no FotMob data")]
    Unreadable,
}

/// The club data embedded in a club page, reduced to what the parsers read.
pub(crate) fn team_payload(html: &str, team_id: i64) -> Result<Value, PageError> {
    let props = page_props(html).ok_or(PageError::Unreadable)?;
    let Some(Value::Object(entries)) = props.get("fallback") else {
        return Err(PageError::Unreadable);
    };
    match entries.get(&format!("team-{team_id}")) {
        Some(payload @ Value::Object(_)) => Ok(trim_team(payload, team_id)),
        Some(Value::Null) => Err(PageError::NotFound),
        // The page of another club, to which this id leads now.
        None if entries
            .iter()
            .any(|(key, value)| key.starts_with("team-") && value.is_object()) =>
        {
            Err(PageError::NotFound)
        }
        _ => Err(PageError::Unreadable),
    }
}

/// The league data embedded in a league page.
pub(crate) fn league_payload(html: &str) -> Result<Value, PageError> {
    let props = page_props(html).ok_or(PageError::Unreadable)?;
    if props.get("details").is_some_and(Value::is_object) {
        Ok(Value::Object(props))
    } else {
        Err(PageError::Unreadable)
    }
}

/// Download a league's page and read its data.
pub(crate) async fn fetch_league(
    client: &HttpClient,
    league_id: i64,
) -> Result<Value, FotmobError> {
    let label = format!("FotMob league {league_id}");
    let request = Request::get(league_page_url(league_id))
        .headers(DEFAULT_HEADERS)
        .headers(PAGE_HEADERS)
        .timeout(PAGE_TIMEOUT);
    let response = client
        .get_ok(&request, &RetryPolicy::FOTMOB)
        .await
        .map_err(|error| map_http(error, &label))?;
    league_payload(&response.text())
        .map_err(|error| FotmobError::Incomplete(format!("{label}: {error}")))
}

/// The parts of a club's data the app reads: 1.3 MB of statistics, fixtures
/// and league tables become some 40 KB in the cache.
pub(crate) fn trim_team(payload: &Value, team_id: i64) -> Value {
    let copy = |from: Option<&Value>, keys: &[&str]| -> Value {
        let mut kept = Map::new();
        for key in keys {
            if let Some(value) = from.and_then(|object| object.get(*key)) {
                kept.insert((*key).to_owned(), value.clone());
            }
        }
        Value::Object(kept)
    };
    let mut kept = match copy(Some(payload), &["name", "squad"]) {
        Value::Object(kept) => kept,
        _ => unreachable!("copy builds an object"),
    };
    kept.insert(
        "details".to_owned(),
        copy(
            payload.get("details"),
            &[
                "id",
                "name",
                "shortName",
                "country",
                "gender",
                "primaryLeagueId",
            ],
        ),
    );
    kept.insert("leagueTables".to_owned(), league_tables(payload));
    kept.insert(
        "transfers".to_owned(),
        copy(payload.get("transfers"), &["data"]),
    );
    kept.insert(
        "overview".to_owned(),
        copy(payload.get("overview"), &["lastLineupStats"]),
    );
    kept.insert(
        "teamForm".to_owned(),
        json!({ team_id.to_string(): team_form(payload, team_id) }),
    );
    Value::Object(kept)
}

/// The teams of every competition table on a club's page, one entry per
/// competition (its groups together), reduced to ids and names.
fn league_tables(payload: &Value) -> Value {
    let mut tables: Vec<Value> = Vec::new();
    for data in payload
        .get("table")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|table| table.get("data"))
    {
        let groups = data
            .get("tables")
            .and_then(Value::as_array)
            .map_or_else(|| std::slice::from_ref(data), Vec::as_slice);
        let teams: Vec<Value> = groups
            .iter()
            .filter_map(|group| group.get("table")?.get("all")?.as_array())
            .flatten()
            .filter_map(|row| Some(json!([row.get("id")?, row.get("name")?])))
            .collect();
        if !teams.is_empty() {
            tables.push(json!({
                "leagueId": data.get("leagueId"),
                "country": data.get("ccode"),
                "teams": teams,
            }));
        }
    }
    Value::Array(tables)
}

/// Every recent-result row of the team, wherever the page lists them (each
/// competition's table repeats them); duplicates are dropped.
pub(crate) fn team_form(payload: &Value, team_id: i64) -> Vec<Value> {
    fn visit(value: &Value, key: &str, rows: &mut Vec<Value>) {
        match value {
            Value::Object(map) => {
                if let Some(found) = map
                    .get("teamForm")
                    .and_then(|forms| forms.get(key))
                    .and_then(Value::as_array)
                {
                    for row in found {
                        if !rows.contains(row) {
                            rows.push(row.clone());
                        }
                    }
                }
                map.values().for_each(|nested| visit(nested, key, rows));
            }
            Value::Array(items) => items.iter().for_each(|nested| visit(nested, key, rows)),
            _ => {}
        }
    }
    let mut rows = Vec::new();
    visit(payload, &team_id.to_string(), &mut rows);
    rows
}

/// A page as FotMob renders it, embedding `props` (tests).
#[cfg(test)]
pub(crate) fn rendered(props: &Value) -> String {
    let data = json!({"props": {"pageProps": props}, "page": "/", "query": {}});
    let data = data.to_string().replace('<', "\\u003c");
    format!(
        r#"<!DOCTYPE html><html><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{data}</script></body></html>"#
    )
}

/// A club page embedding `payload` (tests).
#[cfg(test)]
pub(crate) fn rendered_team(team_id: i64, payload: &Value) -> String {
    rendered(&json!({"fallback": {format!("team-{team_id}"): payload}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_club_is_told_apart_from_an_unreadable_page() {
        let another_club = rendered_team(8, &json!({"details": {}}));
        for page in [rendered_team(7, &Value::Null), another_club] {
            assert_eq!(team_payload(&page, 7), Err(PageError::NotFound), "{page}");
        }
        for page in [
            "<html>Checking your browser</html>".to_owned(),
            rendered(&json!({})),
            rendered(&json!({"fallback": {"club-7": {"details": {}}}})),
            rendered_team(7, &json!("text")),
        ] {
            assert_eq!(team_payload(&page, 7), Err(PageError::Unreadable), "{page}");
        }
        assert_eq!(
            league_payload(&rendered(&json!({}))),
            Err(PageError::Unreadable)
        );
    }

    #[test]
    fn a_club_page_is_reduced_to_what_the_parsers_read() {
        let row = json!({"resultString": "W", "linkToMatch": "/matches/a/b#1"});
        let payload = json!({
            "details": {"id": 7, "name": "Seven FC", "shortName": "Seven", "country": "ENG",
                        "gender": "male", "primaryLeagueId": 47, "sportsTeamJSONLD": {"huge": true}},
            "squad": {"squad": [{"members": []}]},
            "transfers": {"data": {"Players in": []}, "type": "simple"},
            "overview": {"lastLineupStats": {"formation": "4-3-3"}, "topPlayers": [1, 2]},
            "table": [
                {"data": {"leagueId": 47, "ccode": "ENG", "leagueName": "Premier League",
                          "table": {"all": [{"id": 7, "name": "Seven", "pts": 3}, {"id": 8, "name": "Eight"}]}},
                 "teamForm": {"7": [row], "8": [{"resultString": "L"}]}},
                {"data": {"leagueId": 42, "ccode": "INT", "tables": [
                    {"leagueName": "Group A", "table": {"all": [{"id": 7, "name": "Seven"}]}},
                    {"leagueName": "Group B", "table": {"all": [{"id": 9, "name": "Nine"}]}}]},
                 "teamForm": {"7": [row]}},
                {"data": {"leagueId": 1, "table": {"all": []}}},
            ],
            "fixtures": {"allFixtures": []},
            "stats": {"players": []},
        });
        assert_eq!(
            team_payload(&rendered_team(7, &payload), 7).unwrap(),
            json!({
                "squad": {"squad": [{"members": []}]},
                "details": {"id": 7, "name": "Seven FC", "shortName": "Seven", "country": "ENG",
                            "gender": "male", "primaryLeagueId": 47},
                "leagueTables": [
                    {"leagueId": 47, "country": "ENG", "teams": [[7, "Seven"], [8, "Eight"]]},
                    {"leagueId": 42, "country": "INT", "teams": [[7, "Seven"], [9, "Nine"]]},
                ],
                "transfers": {"data": {"Players in": []}},
                "overview": {"lastLineupStats": {"formation": "4-3-3"}},
                "teamForm": {"7": [{"resultString": "W", "linkToMatch": "/matches/a/b#1"}]},
            })
        );
    }

    #[test]
    fn addresses_carry_the_slug_only_when_it_is_known() {
        assert_eq!(
            team_download_url(9825, Some("arsenal")),
            "https://www.fotmob.com/teams/9825/squad/arsenal"
        );
        for unknown in [None, Some("")] {
            assert_eq!(team_download_url(9825, unknown), team_page_url(9825));
        }
        assert_eq!(
            league_page_url(47),
            "https://www.fotmob.com/leagues/47/overview"
        );
    }
}
