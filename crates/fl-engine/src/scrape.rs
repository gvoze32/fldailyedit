//! The fetch stage: one full-coverage scrape.
//!
//! Order: FotMob club pages (squads, transfers, captains), and beside them
//! Wikipedia, Sortitoutsi, Transfermarkt and BeSoccer → Sofascore, and
//! Soccerway for the reports that neither an event nor a live squad can
//! confirm → reconciliation → tactical profiles. FotMob must deliver: a few
//! unread clubs of a full run are reported and left alone, more abort the run.
//! All other sources are best-effort. Cancellation is observed inside every
//! request and backoff wait (through the HTTP client's token) and between the
//! steps.
//!
//! [`UpdateParts`] narrows the work: without `transfers` every supplemental
//! source is skipped and the club pages' transfers dropped;
//! shirt numbers, captains and tactics are likewise only kept or fetched
//! when enabled. The club pages themselves carry squads and last lineups, so
//! they are fetched whenever any club-level part is on.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, NaiveDate, Utc};
use fl_sources::dates::SinceDate;
use fl_sources::fotmob::{ClubsRequest, FotmobError, FotmobOptions, FotmobScraper, ProgressFn};
use fl_sources::http::HttpClient;
use fl_sources::model::{ScrapeResult, Transfer, TransferType, UnreadClub, merge_transfers};
use fl_sources::reconcile::{reconcile_transfer_sources, same_player_name, unconfirmed_routes};
use fl_sources::soccerway::{SoccerwayRequest, fetch_soccerway_transfers};
use fl_sources::supplemental::SourceError;
use fl_sources::tactics::fetch_tactical_updates;
use fl_sources::team_index::clean_name;
use fl_sources::transfermarkt::{TransfermarktRequest, fetch_transfermarkt_transfers};
use fl_sources::{besoccer, sofascore, sortitoutsi, wikipedia};
use tokio::sync::mpsc::UnboundedSender;

use crate::api::{CancelToken, ErrorCode, Progress, Stage, UpdateError, UpdateParts};
use crate::pipeline::window::ScrapeScope;

/// What to fetch.
#[derive(Debug, Clone)]
pub struct ScrapePlan {
    pub scope: ScrapeScope,
    /// A club-focused debug run: only these FotMob clubs, no supplemental sources.
    pub club_filter: Option<Vec<i64>>,
    /// FotMob ids of every save club bound to a FotMob club (full coverage).
    pub bound_club_ids: Vec<i64>,
    /// Those clubs' names in their FotMob page addresses.
    pub team_slugs: HashMap<i64, String>,
    pub now: DateTime<Utc>,
    /// Folder of the FotMob club pages.
    pub team_cache_dir: PathBuf,
    /// File of the FotMob league statistics.
    pub tactics_cache: PathBuf,
    /// Parts of the save this run updates; disabled parts fetch nothing.
    pub parts: UpdateParts,
}

/// Outcome of the fetch stage; transfers are reconciled but not yet ordered.
#[derive(Debug, Default)]
pub struct Scraped {
    pub result: ScrapeResult,
    /// Non-fatal problems worth showing (unavailable supplemental sources...).
    pub warnings: Vec<String>,
}

/// Channel the scrape reports progress through. The receiving side forwards
/// to the front end on its own thread.
#[derive(Clone)]
pub struct Emit(pub UnboundedSender<Progress>);

impl Emit {
    pub(crate) fn say(&self, message: impl Into<String>) {
        self.counted(message, 0, 0);
    }

    pub(crate) fn counted(&self, message: impl Into<String>, current: usize, total: usize) {
        // A closed receiver means the run already ended; nothing to report to.
        let _ = self.0.send(Progress {
            stage: Stage::Fetching,
            message: message.into(),
            current: u32::try_from(current).unwrap_or(u32::MAX),
            total: u32::try_from(total).unwrap_or(u32::MAX),
        });
    }
}

fn is_non_club_name(name: &str) -> bool {
    let key = fl_text::casefold(name.trim());
    fl_text::NON_CLUB_LABELS.contains(&key.as_str())
}

/// The names an event's source and destination club go by.
fn club_names(transfer: &Transfer) -> (&str, &str) {
    fn pick<'a>(full: &'a str, short: &'a str) -> &'a str {
        if full.is_empty() { short } else { full }.trim()
    }
    (
        pick(&transfer.from_club_full_name, &transfer.from_club),
        pick(&transfer.to_club_full_name, &transfer.to_club),
    )
}

/// `names` without repeats and without what is no club.
fn distinct_clubs<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    names
        .filter(|name| !name.is_empty() && !is_non_club_name(name))
        .filter(|name| seen.insert(fl_text::casefold(name)))
        .map(str::to_owned)
        .collect()
}

/// Clubs of the dated events of `batch`, used to filter supplemental routes:
/// the destination, or the source when the destination is not a club.
pub fn supplemental_target_clubs(batch: &[Transfer]) -> Vec<String> {
    let dated = batch.iter().filter(|t| !t.date.is_empty());
    distinct_clubs(dated.map(|transfer| {
        let (source, destination) = club_names(transfer);
        if is_non_club_name(destination) {
            source
        } else {
            destination
        }
    }))
}

/// A club of the save that a source calls by some name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveClub {
    pub fotmob_id: Option<i64>,
}

/// The `unseen` clubs that somebody joined or left according to `reports`.
fn clubs_to_ask_about(reports: &[&Transfer], unseen: impl Fn(&str) -> bool) -> Vec<String> {
    distinct_clubs(reports.iter().flat_map(|report| {
        let (source, destination) = club_names(report);
        [destination, source]
            .into_iter()
            .filter(|name| unseen(name))
    }))
}

/// The routes on the pages of the clubs that were meant. Under a name like
/// `Talleres` another club's page may turn up: the right one tells of somebody
/// whom the `reports` name with the club.
fn of_the_clubs_meant(routes: Vec<Transfer>, reports: &[&Transfer]) -> Vec<Transfer> {
    let mut players_of: HashMap<String, Vec<&str>> = HashMap::new();
    for report in reports {
        let (source, destination) = club_names(report);
        for club in [source, destination] {
            let players = players_of.entry(fl_text::casefold(club)).or_default();
            players.push(&report.player_name);
        }
    }
    let is_reported = |route: &Transfer| {
        [&route.from_club, &route.to_club]
            .into_iter()
            .filter_map(|club| players_of.get(&fl_text::casefold(club)))
            .flatten()
            .any(|player| same_player_name(player, &route.player_name))
    };
    let pages_meant: HashSet<String> = routes
        .iter()
        .filter(|route| is_reported(route))
        .flat_map(|route| route.source_urls.iter().cloned())
        .collect();
    let mut routes = routes;
    routes.retain(|route| {
        route
            .source_urls
            .iter()
            .any(|url| pages_meant.contains(url))
    });
    routes
}

/// Roster observations never take part in cross-source transfer reconciliation.
fn without_roster_observations(batch: Vec<Transfer>) -> Vec<Transfer> {
    batch
        .into_iter()
        .filter(|t| {
            !matches!(
                t.transfer_type,
                TransferType::SquadRegistration | TransferType::ShirtNumberUpdate
            )
        })
        .collect()
}

/// One line about the clubs FotMob has but did not deliver, if any.
fn unread_clubs_warning(
    unread: &[UnreadClub],
    slugs: &HashMap<i64, String>,
    parts: &UpdateParts,
) -> Option<String> {
    const NAMED: usize = 5;
    let mut names: Vec<String> = unread
        .iter()
        .filter(|club| club.exists)
        .map(|club| match slugs.get(&club.team_id_fotmob) {
            Some(slug) if !slug.is_empty() => clean_name(slug),
            _ => format!("club {}", club.team_id_fotmob),
        })
        .collect();
    let (count, clubs) = match names.len() {
        0 => return None,
        1 => (1, "1 club".to_owned()),
        many => (many, format!("{many} clubs")),
    };
    if count > NAMED {
        names.truncate(NAMED);
        names.push(format!("{} more", count - NAMED));
    }
    let effect = if parts.transfers {
        "Players missing from a live squad may have joined one of them, so only those reported to have left were released"
    } else {
        "They keep what the save has"
    };
    Some(format!(
        "FotMob did not deliver {clubs} ({}). {effect}. Run the update again later to finish",
        names.join(", ")
    ))
}

pub(crate) fn fotmob_failure(error: FotmobError) -> UpdateError {
    match error {
        FotmobError::Cancelled => cancelled(),
        FotmobError::Incomplete(message) => UpdateError {
            code: ErrorCode::FetchFailed,
            stage: Some(Stage::Fetching),
            message: format!("Scrape incomplete; no save changes were written. {message}"),
        },
    }
}

fn cancelled() -> UpdateError {
    UpdateError {
        code: ErrorCode::Cancelled,
        stage: Some(Stage::Fetching),
        message: "Update cancelled".into(),
    }
}

/// Unwrap a best-effort source: cancellation aborts, anything else becomes a
/// warning and an empty batch.
fn optional<T: Default>(
    name: &str,
    outcome: Result<T, SourceError>,
    warnings: &mut Vec<String>,
    emit: &Emit,
) -> Result<T, UpdateError> {
    match outcome {
        Ok(value) => Ok(value),
        Err(error) if error.is_cancelled() => Err(cancelled()),
        Err(error) => {
            let warning = format!("{name} unavailable, continuing without it: {error}");
            emit.say(format!("⚠ {warning}"));
            warnings.push(warning);
            Ok(T::default())
        }
    }
}

fn since(scope: &ScrapeScope) -> Option<SinceDate> {
    scope.since.map(SinceDate::Date)
}

type Outcome = Result<Vec<Transfer>, SourceError>;

/// The sources that can be asked before FotMob has answered.
struct IndependentSources {
    wikipedia: Outcome,
    sortitoutsi: Outcome,
    transfermarkt: Outcome,
    besoccer: Outcome,
}

/// Ask them side by side. Transfermarkt and BeSoccer are read through the same
/// page reader, so they take turns.
async fn independent_sources(
    http: &HttpClient,
    scope: &ScrapeScope,
    today: NaiveDate,
) -> IndependentSources {
    let since = since(scope);
    let request = TransfermarktRequest {
        since: since.clone(),
        window: scope.window,
        today,
        max_pages: None,
    };
    let since = since.as_ref();
    let through_the_reader = async {
        (
            fetch_transfermarkt_transfers(http, &request).await,
            besoccer::fetch_besoccer_transfers(http, since, scope.window, today).await,
        )
    };
    let (wikipedia, sortitoutsi, (transfermarkt, besoccer)) = tokio::join!(
        wikipedia::fetch_wikipedia_transfers(http, since, scope.window, today),
        sortitoutsi::fetch_sortitoutsi_transfers(http, since, today),
        through_the_reader,
    );
    IndependentSources {
        wikipedia,
        sortitoutsi,
        transfermarkt,
        besoccer,
    }
}

/// Whether any enabled part reads FotMob club pages (squads, last lineups,
/// captains, shirt numbers). Only a leagues-only run needs none.
pub fn needs_club_pages(parts: &UpdateParts) -> bool {
    parts.transfers
        || parts.shirt_numbers
        || parts.captains
        || parts.formations
        || parts.tactics
        || parts.lineups
}

/// Run the fetch stage. `save_club` finds a club of the save by whatever name
/// a source uses.
pub async fn scrape(
    http: &HttpClient,
    plan: &ScrapePlan,
    save_club: &dyn Fn(&str) -> Option<SaveClub>,
    cancel: &CancelToken,
    emit: &Emit,
) -> Result<Scraped, UpdateError> {
    let today: NaiveDate = plan.now.date_naive();
    let scope = &plan.scope;
    let parts = plan.parts;
    if !needs_club_pages(&parts) {
        return Ok(Scraped::default());
    }
    let cutoff = scope.describe(today);
    let mut warnings = Vec::new();
    let check = || cancel.check(Stage::Fetching);

    let fotmob = FotmobScraper::new(
        http.clone(),
        FotmobOptions {
            cache_dir: Some(plan.team_cache_dir.clone()),
            team_slugs: plan.team_slugs.clone(),
            ..FotmobOptions::default()
        },
    );
    let clubs_request = ClubsRequest {
        since: since(scope),
        window: scope.window,
        skip_match_formations: !parts.formations,
        optional_clubs: false,
    };

    let mut batches: Vec<Vec<Transfer>> = Vec::new();
    let mut roster_updates: Vec<Transfer> = Vec::new();
    let mut captains = Vec::new();
    let mut snapshots = Vec::new();
    let mut pending: Vec<Transfer> = Vec::new();

    check()?;
    let club_ids: &[i64] = plan.club_filter.as_deref().unwrap_or(&plan.bound_club_ids);
    if plan.club_filter.is_some() {
        let clubs = match club_ids.len() {
            1 => "the requested club".to_owned(),
            several => format!("{several} requested clubs"),
        };
        emit.say(format!("Fetching FotMob transfers for {clubs} ({cutoff})"));
    } else if parts.transfers {
        emit.say(format!(
            "Fetching FotMob transfers and squads for {} save clubs ({cutoff})",
            club_ids.len()
        ));
    } else {
        emit.say(format!(
            "Fetching FotMob squads for {} save clubs",
            club_ids.len()
        ));
    }
    let ask_others = plan.club_filter.is_none() && parts.transfers;
    if ask_others {
        emit.say("Asking Wikipedia, Sortitoutsi, Transfermarkt and BeSoccer meanwhile");
    }
    let progress = |message: &str, index: usize, total: usize| {
        emit.counted(message, index, total);
    };
    let progress: ProgressFn<'_> = &progress;
    let others_answered = Cell::new(!ask_others);
    let read_clubs = async {
        let clubs = fotmob
            .fetch_clubs(club_ids, &clubs_request, plan.now, Some(progress))
            .await
            .map_err(fotmob_failure)?;
        emit.say(format!(
            "FotMob squads: {} squads, {} captain markers",
            clubs.squad_snapshots.len(),
            clubs.captain_updates.len()
        ));
        if !others_answered.get() {
            emit.say("Waiting for the other sources");
        }
        Ok::<_, UpdateError>(clubs)
    };
    let read_others = async {
        if !ask_others {
            return Ok(None);
        }
        let answers = independent_sources(http, scope, today).await;
        others_answered.set(true);
        Ok(Some(answers))
    };
    let (club_batch, others) = tokio::try_join!(read_clubs, read_others)?;
    if let Some(warning) = unread_clubs_warning(&club_batch.unread_clubs, &plan.team_slugs, &parts)
    {
        emit.say(format!("⚠ {warning}"));
        warnings.push(warning);
    }
    if parts.transfers {
        batches.push(without_roster_observations(club_batch.transfers));
        pending.extend(club_batch.pending_transfers);
    }
    if parts.shirt_numbers {
        roster_updates.extend(club_batch.roster_updates);
    }
    snapshots.extend(club_batch.squad_snapshots);
    if parts.captains {
        captains.extend(club_batch.captain_updates);
    }

    let mut fast_signals: Vec<Transfer> = Vec::new();
    let mut corroborators: Vec<Transfer> = Vec::new();
    if let Some(others) = others {
        let wikipedia_transfers = optional("Wikipedia", others.wikipedia, &mut warnings, emit)?;
        let (dated, undated): (Vec<_>, Vec<_>) = wikipedia_transfers
            .into_iter()
            .partition(|t| !t.date.is_empty());
        emit.say(format!(
            "Wikipedia: {} dated transfers, {} undated route corroborators",
            dated.len(),
            undated.len()
        ));
        batches.push(dated);
        corroborators.extend(undated);

        fast_signals = optional("Sortitoutsi", others.sortitoutsi, &mut warnings, emit)?;
        emit.say(format!(
            "Sortitoutsi: {} enabled signals",
            fast_signals.len()
        ));

        let transfermarkt = optional("Transfermarkt", others.transfermarkt, &mut warnings, emit)?;
        emit.say(format!(
            "Transfermarkt: {} dated transfers",
            transfermarkt.len()
        ));
        batches.push(transfermarkt);

        let besoccer_routes = optional("BeSoccer", others.besoccer, &mut warnings, emit)?;
        emit.say(format!(
            "BeSoccer: {} corroboration routes",
            besoccer_routes.len()
        ));
        corroborators.extend(besoccer_routes);

        check()?;
        let since = since(scope);
        // A whole live squad needs nobody to tell who came, and one report of
        // who is gone.
        let live_squads: HashSet<i64> = snapshots
            .iter()
            .filter(|squad| squad.complete)
            .map(|squad| squad.team_id_fotmob)
            .collect();
        let unseen = |name: &str| {
            save_club(name)
                .is_some_and(|club| club.fotmob_id.is_none_or(|id| !live_squads.contains(&id)))
        };
        let reports = unconfirmed_routes(batches.iter().flatten(), &corroborators);
        let mut soccerway = SoccerwayRequest::new(today, clubs_to_ask_about(&reports, unseen));
        soccerway.since.clone_from(&since);
        soccerway.window = scope.window;
        emit.say(format!(
            "Asking Sofascore, and Soccerway about {} clubs without a live squad",
            soccerway.club_names.len()
        ));
        let target_clubs = supplemental_target_clubs(&batches[0]);
        let (sofascore_routes, soccerway_routes) = tokio::join!(
            sofascore::fetch_sofascore_transfers(
                http,
                since.as_ref(),
                scope.window,
                today,
                &target_clubs,
            ),
            fetch_soccerway_transfers(http, &soccerway),
        );
        let sofascore_routes = optional("Sofascore", sofascore_routes, &mut warnings, emit)?;
        emit.say(format!(
            "Sofascore: {} corroboration routes",
            sofascore_routes.len()
        ));
        let soccerway_routes = optional("Soccerway", soccerway_routes, &mut warnings, emit)?;
        let soccerway_routes = of_the_clubs_meant(soccerway_routes, &reports);
        emit.say(format!(
            "Soccerway: {} corroboration routes",
            soccerway_routes.len()
        ));
        corroborators.extend(sofascore_routes);
        corroborators.extend(soccerway_routes);
    }

    let reports = corroborators.clone();
    let transfers = if !fast_signals.is_empty() || !corroborators.is_empty() || batches.len() > 1 {
        reconcile_transfer_sources(batches, fast_signals, corroborators)
    } else {
        merge_transfers(batches.into_iter().flatten().collect())
    };
    if parts.transfers {
        emit.say(format!("{} unique transfers to process", transfers.len()));
    }
    let roster_updates = merge_transfers(roster_updates);

    let mut tactical_updates = Vec::new();
    if parts.tactics {
        check()?;
        emit.say("Preparing evidence-gated tactical settings from FotMob");
        match fetch_tactical_updates(http, &snapshots, &plan.tactics_cache, plan.now).await {
            Ok(updates) => tactical_updates = updates,
            Err(FotmobError::Cancelled) => return Err(cancelled()),
            Err(error) => {
                let warning =
                    format!("Tactical stats unavailable; preserving saved game plans: {error}");
                emit.say(format!("⚠ {warning}"));
                warnings.push(warning);
            }
        }
    }

    Ok(Scraped {
        result: ScrapeResult {
            transfers,
            captain_updates: captains,
            squad_snapshots: snapshots,
            roster_updates,
            tactical_updates,
            pending_transfers: pending,
            reports,
            club_pages: club_batch.club_pages,
            unread_clubs: club_batch.unread_clubs,
        },
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use fl_sources::dates::Window;
    use fl_sources::http::{BoxFuture, HttpError, Request, Response, Transport, TransportError};
    use tokio::sync::Semaphore;

    use super::*;

    const FOTMOB: &str = "https://www.fotmob.com/";
    const WIKIPEDIA: &str = "https://en.wikipedia.org/";
    const SOCCERWAY: &str = "https://s.livesport.services/";

    /// The page of club 1, which has just signed someone from club 90 and sold
    /// someone, with its live squad.
    const CLUB_PAGE: &str = r##"<script id="__NEXT_DATA__" type="application/json">
        {"props": {"pageProps": {"fallback": {"team-1": {
            "details": {"id": 1, "name": "Inside", "primaryLeagueId": 47},
            "transfers": {"data": {"Players in": [{
                "name": "Some Player", "playerId": 7, "transferDate": "2026-10-20T10:00:00Z",
                "fromClub": "Outside", "fromClubId": 90, "toClub": "Inside", "toClubId": 1
            }, {
                "name": "Next Player", "playerId": 8, "transferDate": "2026-12-20T10:00:00Z",
                "fromClub": "Outside", "fromClubId": 90, "toClub": "Inside", "toClubId": 1
            }], "Players out": [{
                "name": "Fifth Player", "playerId": 9, "transferDate": "2026-10-19T10:00:00Z",
                "fromClub": "Inside", "fromClubId": 1, "toClub": "Unseen Buyer", "toClubId": 91
            }]}},
            "overview": {"lastLineupStats": {
                "starters": [{"id": 11, "name": "A", "isCaptain": true}]
            }},
            "table": [{"teamForm": {"1": [{
                "resultString": "W", "linkToMatch": "/matches/a-vs-b/x#5", "tooltipText": {
                    "utcTime": "2026-10-18T12:00:00Z", "homeTeamId": 1, "awayTeamId": 90
                }
            }]}}],
            "squad": {"squad": [{"title": "keepers", "members": [
                {"id": 11, "name": "A", "shirtNumber": 1}, {"id": 12, "name": "B"}, {"id": 13, "name": "C"},
                {"id": 14, "name": "D"}, {"id": 15, "name": "E"}, {"id": 16, "name": "F"},
                {"id": 17, "name": "G"}, {"id": 18, "name": "H"}, {"id": 19, "name": "I"},
                {"id": 20, "name": "J"}, {"id": 21, "name": "K"}
            ]}]}
        }}}}}
        </script>"##;

    /// A list with undated transfers into club 1 and into clubs of the save
    /// that FotMob does not have, one of them known from club 1's page, and
    /// one between others.
    const WIKIPEDIA_LIST: &str = r#"{"query": {
        "categorymembers": [{"title": "List of transfers"}],
        "pages": {"1": {"title": "List of transfers", "revisions": [{"slots": {"main": {"*":
            "=== Inside ===\nIn:\n{{fs player|name=Another Player|other=from Outside}}\n=== Unseen ===\nIn:\n{{fs player|name=Fourth Player|other=from Outside}}\n=== Unseen Buyer ===\nIn:\n{{fs player|name=Fifth Player|other=from Inside}}\n=== Elsewhere ===\nOut:\n{{fs player|name=Third Player|other=to Outside}}"
        }}}]}}
    }}"#;

    /// A web where only FotMob and Wikipedia have something to say, and where
    /// requests to one site are held back until another one has been asked.
    struct Held {
        /// The site that waits, and whom it waits for.
        waits: (&'static str, &'static str),
        awaited: Semaphore,
        requested: Mutex<Vec<String>>,
        /// FotMob's answer: status and body.
        fotmob: (u16, String),
    }

    impl Held {
        fn new(waits: (&'static str, &'static str), (status, body): (u16, &str)) -> Arc<Self> {
            Arc::new(Self {
                waits,
                awaited: Semaphore::new(0),
                requested: Mutex::default(),
                fotmob: (status, body.to_owned()),
            })
        }

        fn requested(&self, site: &str) -> Vec<String> {
            let requested = self.requested.lock().unwrap();
            let matching = requested.iter().filter(|url| url.starts_with(site));
            matching.cloned().collect()
        }
    }

    impl Transport for Held {
        fn execute<'a>(
            &'a self,
            request: &'a Request,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            self.requested.lock().unwrap().push(request.url.clone());
            let (waiting, awaited) = self.waits;
            Box::pin(async move {
                if request.url.starts_with(awaited) {
                    self.awaited.add_permits(1_000);
                }
                if request.url.starts_with(waiting) {
                    let _permit = self.awaited.acquire().await;
                }
                let (status, body) = if request.url.starts_with(FOTMOB) {
                    (self.fotmob.0, self.fotmob.1.as_str())
                } else if request.url.starts_with(WIKIPEDIA) {
                    (200, WIKIPEDIA_LIST)
                } else {
                    (404, "")
                };
                Ok(Response {
                    status,
                    headers: Default::default(),
                    body: body.into(),
                })
            })
        }
    }

    /// Fetch for a save with club 1 in it.
    fn scrape_from(web: &Arc<Held>) -> (Result<Scraped, UpdateError>, Vec<String>) {
        scrape_with(web, UpdateParts::FULL, vec![1], false)
    }

    /// Fetch `clubs`, as the clubs of the save or as those a debug run asks
    /// for; a run that hangs fails.
    fn scrape_with(
        web: &Arc<Held>,
        parts: UpdateParts,
        clubs: Vec<i64>,
        only_these: bool,
    ) -> (Result<Scraped, UpdateError>, Vec<String>) {
        let caches = tempfile::tempdir().unwrap();
        let plan = ScrapePlan {
            scope: ScrapeScope {
                since: None,
                window: Window::All,
            },
            club_filter: only_these.then(|| clubs.clone()),
            bound_club_ids: clubs,
            team_slugs: HashMap::new(),
            now: "2026-10-24T12:00:00Z".parse().unwrap(),
            team_cache_dir: caches.path().join("clubs"),
            tactics_cache: caches.path().join("tactics.json"),
            parts,
        };
        let http = HttpClient::builder()
            .transport(Arc::clone(web) as Arc<dyn Transport>)
            .skip_sleeps(true)
            .build()
            .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let (emit, cancel) = (Emit(sender), CancelToken::new());
            let save_club = |name: &str| match name {
                "Inside" => Some(SaveClub { fotmob_id: Some(1) }),
                "Unseen" | "Unseen Buyer" => Some(SaveClub { fotmob_id: None }),
                _ => None,
            };
            let work = scrape(&http, &plan, &save_club, &cancel, &emit);
            let limit = Duration::from_secs(20);
            tokio::time::timeout(limit, work).await.expect("it hangs")
        });
        let said = std::iter::from_fn(|| receiver.try_recv().ok());
        (result, said.map(|progress| progress.message).collect())
    }

    #[test]
    fn other_sources_are_asked_while_fotmob_is_read() {
        let web = Held::new((FOTMOB, WIKIPEDIA), (200, CLUB_PAGE));
        let (scraped, said) = scrape_from(&web);
        assert_eq!(scraped.unwrap().result.transfers.len(), 2);
        let line = |start: &str| said.iter().position(|line| line.starts_with(start));
        assert!(line("FotMob squads:").unwrap() < line("Wikipedia:").unwrap());
    }

    #[test]
    fn soccerway_is_asked_about_save_clubs_without_a_live_squad() {
        let web = Held::new((SOCCERWAY, FOTMOB), (200, CLUB_PAGE));
        let scraped = scrape_from(&web).0.unwrap();
        // What nobody has confirmed is still a report.
        assert!(!scraped.result.reports.is_empty());
        // The sale to the other one is known.
        let searches = web.requested(SOCCERWAY);
        assert!(!searches.is_empty());
        assert!(searches.iter().all(|url| url.contains("q=Unseen&")));
    }

    #[test]
    fn a_part_that_is_off_costs_no_request_and_leaves_no_data() {
        let fetch = |parts: UpdateParts, only_these: bool| {
            let web = Held::new((WIKIPEDIA, FOTMOB), (200, CLUB_PAGE));
            let scraped = scrape_with(&web, parts, vec![1], only_these).0.unwrap();
            let found = [
                scraped.result.transfers.len(),
                scraped.result.pending_transfers.len(),
                scraped.result.roster_updates.len(),
                scraped.result.captain_updates.len(),
            ];
            let asked = |page: &str| !web.requested(&format!("{FOTMOB}{page}/")).is_empty();
            let asked = (
                ["teams", "matches", "leagues"].map(asked),
                !web.requested(WIKIPEDIA).is_empty(),
            );
            (found, asked)
        };
        let only = |pick: fn(&mut UpdateParts) -> &mut bool| {
            let mut parts = UpdateParts::NONE;
            *pick(&mut parts) = true;
            parts
        };
        let club = [true, false, false];
        for (parts, found, asked) in [
            (UpdateParts::FULL, [2, 1, 1, 1], ([true; 3], true)),
            (only(|p| &mut p.transfers), [2, 1, 0, 0], (club, true)),
            (only(|p| &mut p.shirt_numbers), [0, 0, 1, 0], (club, false)),
            (only(|p| &mut p.captains), [0, 0, 0, 1], (club, false)),
            (only(|p| &mut p.lineups), [0; 4], (club, false)),
            (
                only(|p| &mut p.formations),
                [0; 4],
                ([true, true, false], false),
            ),
            (
                only(|p| &mut p.tactics),
                [0; 4],
                ([true, false, true], false),
            ),
            (only(|p| &mut p.leagues), [0; 4], ([false; 3], false)),
        ] {
            assert_eq!(fetch(parts, false), (found, asked), "{parts:?}");
        }
        // A debug run asks FotMob alone.
        assert!(!fetch(UpdateParts::FULL, true).1.1);
    }

    #[test]
    fn clubs_fotmob_does_not_deliver_are_warned_about() {
        let clubs: Vec<i64> = (1..=20).collect();
        let entry = r#""team-1": "#;
        let (head, club) = CLUB_PAGE.split_once(entry).unwrap();
        let club = club.split_once("}}}}}").unwrap().0;
        // Of club 20 there is nothing to read.
        let page_of = |id: &i64| match id {
            20 => r#""team-20": """#.to_owned(),
            _ => format!(r#""team-{id}": {club}}}"#),
        };
        let pages: Vec<String> = clubs.iter().map(page_of).collect();
        let page = format!("{head}{}}}}}}}}}\n</script>", pages.join(", "));
        let web = Held::new((WIKIPEDIA, FOTMOB), (200, &page));
        let (scraped, said) = scrape_with(&web, UpdateParts::FULL, clubs, false);
        let warnings = scraped.unwrap().warnings;
        assert!(warnings[0].contains("1 club (club 20)"), "{warnings:?}");
        assert!(said.iter().any(|line| line.ends_with(&warnings[0])));
    }

    /// Asked about Talleres (of Córdoba), and about Dundee.
    #[test]
    fn the_page_of_another_club_of_that_name_is_left_out() {
        let named = |player: &str, from: &str, to: &str, page: &str| Transfer {
            player_name: player.into(),
            source_urls: vec![page.into()],
            ..transfer("2026-08-01", from, to, "")
        };
        let reports = [
            named("Juan Pérez", "River Plate", "Talleres", "a list"),
            named("John Smith", "Dundee", "Celtic", "a list"),
        ];
        let reports: Vec<&Transfer> = reports.iter().collect();
        let routes = vec![
            named("Somebody", "Talleres", "Lanús", "talleres-remedios"),
            named("Perez Diego", "Colón", "Talleres", "talleres-remedios"),
            named("Smith John", "Dundee", "Celtic FC", "dundee"),
            named("Somebody Else", "Hibernian", "Dundee", "dundee"),
        ];
        let kept = of_the_clubs_meant(routes, &reports);
        let players: Vec<&str> = kept.iter().map(|route| &*route.player_name).collect();
        assert_eq!(players, ["Smith John", "Somebody Else"]);
    }

    #[test]
    fn a_source_that_fails_is_a_warning_but_a_cancelled_run_ends() {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut warnings = Vec::new();
        let mut ask = |error: SourceError| {
            optional::<Vec<Transfer>>("Somebody", Err(error), &mut warnings, &Emit(sender.clone()))
        };
        assert!(
            ask(SourceError::Unavailable("shut".into()))
                .unwrap()
                .is_empty()
        );
        let cancelled = ask(SourceError::Http(HttpError::Cancelled)).unwrap_err();
        assert_eq!(cancelled.code, ErrorCode::Cancelled);
        assert_eq!(
            warnings,
            ["Somebody unavailable, continuing without it: shut"]
        );
    }

    #[test]
    fn a_run_without_fotmob_does_not_wait_for_the_others() {
        // Nobody ever asks for the address Wikipedia waits for.
        let web = Held::new((WIKIPEDIA, "https://nowhere/"), (500, ""));
        let (scraped, _) = scrape_from(&web);
        assert_eq!(scraped.unwrap_err().code, ErrorCode::FetchFailed);
    }

    fn transfer(date: &str, from: &str, to: &str, to_full: &str) -> Transfer {
        Transfer {
            date: date.into(),
            from_club: from.into(),
            to_club: to.into(),
            to_club_full_name: to_full.into(),
            ..Transfer::default()
        }
    }

    #[test]
    fn target_clubs_prefer_destination_then_source_and_skip_undated() {
        let batch = vec![
            transfer("2026-01-02", "A FC", "B United", "B United FC"),
            transfer("2026-01-03", "C City", "Free agent", ""),
            transfer("", "X", "Y", ""),
            transfer("2026-01-04", "D", "b united fc", ""),
            transfer("2026-01-05", "Retired", "Unattached", ""),
        ];
        assert_eq!(
            supplemental_target_clubs(&batch),
            vec!["B United FC".to_owned(), "C City".to_owned()]
        );
    }

    #[test]
    fn the_unseen_clubs_of_every_report_are_asked_about() {
        let reports = [
            transfer("", "Outside", "Inside", "Inside FC"),
            transfer("", "Other Inside", "Outside", ""),
            transfer("", "Third Inside", "Inside FC", ""),
            transfer("", "Outside", "Elsewhere", ""),
        ];
        let reports: Vec<&Transfer> = reports.iter().collect();
        assert_eq!(
            clubs_to_ask_about(&reports, |name| name.contains("Inside")),
            ["Inside FC", "Other Inside", "Third Inside"]
        );
    }

    #[test]
    fn unread_clubs_are_named_in_one_warning() {
        let unread = |id: i64, exists: bool| UnreadClub {
            team_id_fotmob: id,
            exists,
            reason: "HTTP 503".into(),
        };
        let slugs = HashMap::from([
            (1, "arsenal".to_owned()),
            (2, "real-madrid".to_owned()),
            (3, String::new()),
        ]);
        let warn = |clubs: &[UnreadClub]| unread_clubs_warning(clubs, &slugs, &UpdateParts::FULL);
        assert_eq!(warn(&[]), None);
        assert_eq!(warn(&[unread(1, false)]), None, "FotMob has no such club");
        let one = warn(&[unread(1, true)]).unwrap();
        assert!(
            one.starts_with("FotMob did not deliver 1 club (Arsenal). "),
            "{one}"
        );
        let some = warn(&[unread(1, true), unread(2, true), unread(3, true)]).unwrap();
        assert!(
            some.contains("3 clubs (Arsenal, Real Madrid, club 3)"),
            "{some}"
        );
        let released = "only those reported to have left were released";
        assert!(one.contains(released), "{one}");
        let shirts = UpdateParts {
            shirt_numbers: true,
            ..UpdateParts::NONE
        };
        let shirts = unread_clubs_warning(&[unread(1, true)], &slugs, &shirts).unwrap();
        assert!(!shirts.contains(released), "{shirts}");
        let many: Vec<UnreadClub> = (10..18).map(|id| unread(id, true)).collect();
        assert!(warn(&many).unwrap().contains("club 14, 3 more)"));
    }

    #[test]
    fn roster_observations_are_removed_from_event_batches() {
        let shirt = Transfer {
            transfer_type: TransferType::ShirtNumberUpdate,
            ..Transfer::default()
        };
        let real = Transfer {
            transfer_type: TransferType::Loan,
            ..Transfer::default()
        };
        let kept = without_roster_observations(vec![shirt, real]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].transfer_type, TransferType::Loan);
    }
}
