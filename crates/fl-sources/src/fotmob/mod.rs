//! FotMob: club pages (transfers, squads, shirt numbers, captains, last
//! lineup, formation) and their parsers.
//!
//! Failure policy: a club whose page cannot be read is left out and named in
//! [`ScrapeResult::unread_clubs`], so the caller knows which squads it has
//! not seen. That is tolerated for a few clubs of a full run only; more than
//! that (or any club of a short list) aborts the scrape with
//! [`FotmobError::Incomplete`]. A payload that *parses* oddly never aborts
//! anything: the affected fields are simply missing (one shifted payload
//! never kills every club's gather).

pub(crate) mod cache;
pub(crate) mod page;
pub(crate) mod parse;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use futures_util::future::try_join_all;
use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use tokio::sync::Semaphore;

use self::cache::{CachedFormation, TEAM_CACHE_TTL, TeamPayloadCache};
pub use self::page::team_page_url;
use self::page::{PAGE_HEADERS, PAGE_TIMEOUT, PageError, team_download_url, team_payload};
pub use self::parse::window_disposition;
use self::parse::{
    MIN_SQUAD_MEMBERS, extract_captain, extract_club_page, extract_squad_snapshot,
    extract_transfers_from_team_data, formation_from_match_page, latest_team_match_page,
    payload_team_name, shirt_number_updates,
};
use crate::dates::{DateError, DateRange, SinceDate, Window, resolve_date_range};
use crate::http::{HttpClient, HttpError, Request, RetryPolicy};
use crate::leagues::{TeamLeague, parse_team_league};
use crate::model::{
    CaptainUpdate, ClubPage, ScrapeResult, SquadSnapshot, Transfer, UnreadClub, merge_transfers,
};

/// Of a full run's clubs, one in this many may stay unread.
const CLUBS_PER_TOLERATED_GAP: usize = 20;
/// When not even one club was read after this many, FotMob is refusing us.
const GIVE_UP_AFTER: usize = 5;
/// A club read this recently exists: an empty page is FotMob's trouble then.
const KNOWN_CLUB_AGE: Duration = Duration::days(30);

/// Headers every FotMob request carries.
pub const DEFAULT_HEADERS: [(&str, &str); 3] = [
    (
        "User-Agent",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/128.0.0.0 Safari/537.36",
    ),
    ("Accept", "application/json, text/plain, */*"),
    ("Referer", "https://www.fotmob.com/"),
];

#[derive(Debug, thiserror::Error)]
pub enum FotmobError {
    /// The source failed before a complete snapshot was read; apply nothing.
    #[error("{0}")]
    Incomplete(String),
    #[error("scrape cancelled")]
    Cancelled,
}

impl From<DateError> for FotmobError {
    fn from(error: DateError) -> Self {
        Self::Incomplete(error.to_string())
    }
}

fn map_http(error: HttpError, label: &str) -> FotmobError {
    match error {
        HttpError::Cancelled => FotmobError::Cancelled,
        HttpError::Status { status, .. } => {
            FotmobError::Incomplete(format!("{label} returned HTTP {status}"))
        }
        HttpError::Transport { source, .. } => {
            FotmobError::Incomplete(format!("Error fetching {label}: {source}"))
        }
        HttpError::Json { message, .. } => {
            FotmobError::Incomplete(format!("Error fetching {label}: {message}"))
        }
    }
}

/// Tunables of a [`FotmobScraper`].
#[derive(Debug, Clone)]
pub struct FotmobOptions {
    /// Directory of the per-team payload cache; `None` disables caching.
    pub cache_dir: Option<PathBuf>,
    /// Cached payloads younger than this are reused without a request.
    pub cache_ttl: Duration,
    /// Clubs fetched concurrently.
    pub club_concurrency: usize,
    /// Pause after each club that needed a network request (held while the
    /// club's concurrency slot is taken).
    pub club_cooldown: StdDuration,
    pub retry: RetryPolicy,
    /// Each club's name in its page address, by FotMob id. A club without one
    /// is still found, through a redirect.
    pub team_slugs: HashMap<i64, String>,
}

impl Default for FotmobOptions {
    fn default() -> Self {
        Self {
            cache_dir: None,
            cache_ttl: TEAM_CACHE_TTL,
            club_concurrency: 4,
            club_cooldown: StdDuration::from_millis(500),
            retry: RetryPolicy::FOTMOB,
            team_slugs: HashMap::new(),
        }
    }
}

/// Date scope for club scrapes.
#[derive(Debug, Clone, Default)]
pub struct ClubsRequest {
    pub since: Option<SinceDate>,
    pub window: Window,
    /// Do not open a finished match page when the team payload has no last
    /// lineup (callers that never use formations).
    pub skip_match_formations: bool,
    /// These clubs are guesses, not clubs of the save: any number of them may
    /// stay unread. FotMob refusing the first few still ends the scrape.
    pub optional_clubs: bool,
}

/// Progress callback: `(message, index, total)`.
pub type ProgressFn<'a> = &'a (dyn Fn(&str, usize, usize) + Send + Sync);

pub struct FotmobScraper {
    http: HttpClient,
    options: FotmobOptions,
}

/// Why one club's data could not be read.
#[derive(Debug)]
enum ClubError {
    /// FotMob has no club under this id.
    NoSuchClub,
    /// The club exists as far as we know, but its page gave nothing.
    Unread(String),
    Cancelled,
}

impl From<FotmobError> for ClubError {
    fn from(error: FotmobError) -> Self {
        match error {
            FotmobError::Cancelled => Self::Cancelled,
            FotmobError::Incomplete(message) => Self::Unread(message),
        }
    }
}

struct ClubResult {
    transfers: Vec<Transfer>,
    pending: Vec<Transfer>,
    roster_updates: Vec<Transfer>,
    snapshot: SquadSnapshot,
    captains: Vec<CaptainUpdate>,
    page: ClubPage,
}

struct ClubRun<'a> {
    cache: &'a TeamPayloadCache,
    permits: Semaphore,
    range: DateRange,
    now: DateTime<Utc>,
    total: usize,
    /// Clubs dealt with so far, read or not (progress counter).
    done: AtomicUsize,
    /// Clubs without data so far.
    gaps: Mutex<Vec<UnreadClub>>,
    progress: Option<ProgressFn<'a>>,
    skip_match_formations: bool,
    optional_clubs: bool,
}

impl ClubRun<'_> {
    fn report(&self, message: &str) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(progress) = self.progress {
            progress(message, done, self.total);
        }
    }

    /// Note a club without data; an error once there are too many to go on.
    fn note_gap(&self, gap: UnreadClub) -> Result<(), FotmobError> {
        let mut gaps = self.gaps.lock().unwrap_or_else(PoisonError::into_inner);
        self.report(&format!(
            "FotMob squads — club {} could not be read",
            gap.team_id_fotmob
        ));
        let done = self.done.load(Ordering::Relaxed);
        gaps.push(gap);
        // "No such club" is an answer.
        let unanswered = gaps.iter().filter(|gap| gap.exists).count();
        let refused = unanswered >= GIVE_UP_AFTER && gaps.len() == done;
        let tolerated = self.optional_clubs || gaps.len() <= self.total / CLUBS_PER_TOLERATED_GAP;
        if tolerated && !refused {
            return Ok(());
        }
        let last = gaps.last().expect("a gap was just added");
        Err(FotmobError::Incomplete(if gaps.len() == 1 {
            format!(
                "FotMob club {} could not be read: {}",
                last.team_id_fotmob, last.reason
            )
        } else {
            format!(
                "FotMob gave no data for {} of the first {done} clubs (club {}: {}); try again later",
                gaps.len(),
                last.team_id_fotmob,
                last.reason
            )
        }))
    }
}

/// Whoever is in a club's squad is no longer at another where he played last.
fn drop_who_is_elsewhere(squads: &mut Vec<SquadSnapshot>) {
    let listed: HashSet<i64> = squads
        .iter()
        .filter(|squad| squad.complete)
        .flat_map(|squad| &squad.members)
        .filter_map(|member| member.player_id_fotmob)
        .collect();
    for squad in squads.iter_mut().filter(|squad| !squad.complete) {
        let is_elsewhere = |id: i64| listed.contains(&id);
        squad
            .members
            .retain(|member| !member.player_id_fotmob.is_some_and(is_elsewhere));
    }
    squads.retain(|squad| squad.members.len() >= MIN_SQUAD_MEMBERS);
}

impl FotmobScraper {
    pub fn new(http: HttpClient, options: FotmobOptions) -> Self {
        Self { http, options }
    }

    /// One club's data through the cache: its page is revalidated with
    /// ETag/Last-Modified when a validator is stored, and a stale payload is
    /// never accepted after a failure. A page without the club's data is asked
    /// for once more, since FotMob also renders one when its own data is late.
    async fn fetch_team(
        &self,
        team_id: i64,
        cache: &TeamPayloadCache,
        now: DateTime<Utc>,
    ) -> Result<Arc<Value>, ClubError> {
        let slug = self.options.team_slugs.get(&team_id).map(String::as_str);
        let url = team_download_url(team_id, slug);
        let conditional = cache.conditional_headers(team_id);
        let request = Request::get(url)
            .headers(DEFAULT_HEADERS)
            .headers(PAGE_HEADERS)
            .headers(conditional.iter().cloned())
            .timeout(PAGE_TIMEOUT);
        let mut problem = PageError::Unreadable;
        for attempt in 0..2 {
            if attempt > 0 {
                self.http
                    .pause(self.options.club_cooldown * 4)
                    .await
                    .map_err(|e| map_http(e, "club page"))?;
            }
            let response = self
                .http
                .execute(&request, &self.options.retry)
                .await
                .map_err(|e| map_http(e, "the club page"))?;
            problem = match response.status {
                200 => match team_payload(&response.text(), team_id) {
                    Ok(data) => return Ok(cache.update(team_id, data, &response, now)),
                    Err(problem) => problem,
                },
                304 => {
                    return cache
                        .touch(team_id, now)
                        .ok_or_else(|| ClubError::Unread("the cached page is gone".to_owned()));
                }
                404 | 410 => PageError::NotFound,
                status => {
                    return Err(ClubError::Unread(format!(
                        "the club page returned HTTP {status}"
                    )));
                }
            };
        }
        if problem == PageError::NotFound && !cache.fetched_within(team_id, KNOWN_CLUB_AGE, now) {
            return Err(ClubError::NoSuchClub);
        }
        Err(ClubError::Unread(problem.to_string()))
    }

    /// Read a team's shape from its latest finished match page (optional;
    /// every failure but cancellation just means "no formation").
    pub(crate) async fn fetch_latest_team_formation(
        &self,
        data: &Value,
        team_id: i64,
        team_name: &str,
        cache: &TeamPayloadCache,
    ) -> Result<Option<(String, String)>, FotmobError> {
        let Some((page_url, match_team_name)) = latest_team_match_page(data, team_id) else {
            return Ok(None);
        };
        let details = data.get("details");
        let mut names: Vec<String> = vec![team_name.to_owned()];
        names.extend(match_team_name);
        for key in ["name", "shortName"] {
            names.push(crate::lenient::str_or_empty(
                details.and_then(|d| d.get(key)),
            ));
        }
        let mut visible_names: Vec<String> = Vec::new();
        for name in names.into_iter().filter(|n| !n.is_empty()) {
            if !visible_names.contains(&name) {
                visible_names.push(name);
            }
        }
        match cache.formation(team_id, &page_url, &visible_names) {
            CachedFormation::Known(Some(formation)) => return Ok(Some((formation, page_url))),
            CachedFormation::Known(None) => return Ok(None),
            CachedFormation::Missing => {}
        }
        let request = Request::get(page_url.as_str())
            .headers(DEFAULT_HEADERS)
            .headers(PAGE_HEADERS);
        let html = match self.http.execute(&request, &self.options.retry).await {
            Ok(response) if response.status == 200 => response.text(),
            Ok(response) => {
                tracing::debug!(
                    "Skipping optional FotMob formation page {page_url}: HTTP {}",
                    response.status
                );
                return Ok(None);
            }
            Err(HttpError::Cancelled) => return Err(FotmobError::Cancelled),
            Err(error) => {
                tracing::debug!("Skipping optional FotMob formation page {page_url}: {error}");
                return Ok(None);
            }
        };
        let formation = formation_from_match_page(&html, &visible_names);
        cache.set_formation(team_id, &page_url, &visible_names, formation.clone());
        if formation.is_none() {
            tracing::debug!("No named lineup formation found on FotMob match page {page_url}");
        }
        Ok(formation.map(|f| (f, page_url)))
    }

    /// The club's data, `None` for a club that stays unread; an error once
    /// too many of them do.
    async fn fetch_club(
        &self,
        run: &ClubRun<'_>,
        team_id: i64,
    ) -> Result<Option<ClubResult>, FotmobError> {
        let _slot = run
            .permits
            .acquire()
            .await
            .expect("semaphore is never closed");
        tracing::info!("Fetching FotMob club {team_id}...");
        let cached = run.cache.fresh_payload(team_id, run.now);
        let used_network = cached.is_none();
        let fetched = match cached {
            Some(data) => Ok(data),
            None => self.fetch_team(team_id, run.cache, run.now).await,
        };
        let result = match fetched {
            Ok(data) => self.read_club(run, team_id, &data).await.map(Some),
            Err(ClubError::Cancelled) => return Err(FotmobError::Cancelled),
            Err(error) => {
                let (exists, reason) = match error {
                    ClubError::Unread(reason) => (true, reason),
                    _ => (false, "FotMob has no club under this id".to_owned()),
                };
                tracing::warn!("FotMob club {team_id} could not be read: {reason}");
                run.note_gap(UnreadClub {
                    team_id_fotmob: team_id,
                    exists,
                    reason,
                })
                .map(|()| None)
            }
        }?;

        // Cooldown while independent clubs progress concurrently; payloads
        // served from the fresh cache made no request.
        if used_network {
            self.http
                .pause(self.options.club_cooldown)
                .await
                .map_err(|e| map_http(e, "club cooldown"))?;
        }
        Ok(result)
    }

    async fn read_club(
        &self,
        run: &ClubRun<'_>,
        team_id: i64,
        data: &Value,
    ) -> Result<ClubResult, FotmobError> {
        let team_name = payload_team_name(data, &team_id.to_string());
        run.report(&format!("FotMob squads — {team_name}"));
        let today = run.now.date_naive();
        let (transfers, pending) =
            extract_transfers_from_team_data(data, run.range.0, run.range.1, today);
        let mut snapshot = extract_squad_snapshot(data, team_id, &team_name, today);
        let roster_updates = shirt_number_updates(&snapshot.members, team_id, &team_name);
        let found_formation =
            if snapshot.complete && snapshot.formation.is_none() && !run.skip_match_formations {
                self.fetch_latest_team_formation(data, team_id, &snapshot.club_name, run.cache)
                    .await?
            } else {
                None
            };
        if let Some((formation, source_url)) = found_formation {
            snapshot.formation = Some(formation);
            snapshot.formation_source_url = source_url;
        }
        let captains = extract_captain(data, team_id, &team_name)
            .into_iter()
            .collect();
        Ok(ClubResult {
            transfers,
            pending,
            roster_updates,
            snapshot,
            captains,
            page: extract_club_page(data, team_id, &team_name),
        })
    }

    /// Current league of each of `team_ids`, in request order, read through
    /// the club cache. A club whose page cannot be read or names no league is
    /// left out (the caller decides what a thin sample is worth); only
    /// cancellation is an error.
    pub async fn fetch_team_leagues(
        &self,
        team_ids: &[i64],
        now: DateTime<Utc>,
    ) -> Result<Vec<TeamLeague>, FotmobError> {
        let cache =
            TeamPayloadCache::new(self.options.cache_dir.as_deref(), self.options.cache_ttl);
        let results: Vec<(i64, Result<Arc<Value>, ClubError>)> =
            stream::iter(team_ids.iter().copied())
                .map(|team_id| {
                    let cache = &cache;
                    async move {
                        let data = match cache.fresh_payload(team_id, now) {
                            Some(data) => Ok(data),
                            None => self.fetch_team(team_id, cache, now).await,
                        };
                        (team_id, data)
                    }
                })
                .buffered(self.options.club_concurrency.max(1))
                .collect()
                .await;
        cache.save();
        let mut leagues = Vec::with_capacity(results.len());
        for (team_id, result) in results {
            match result {
                Ok(data) => leagues.extend(parse_team_league(team_id, &data)),
                Err(ClubError::Cancelled) => return Err(FotmobError::Cancelled),
                Err(error) => tracing::warn!("FotMob club {team_id} has no league info: {error:?}"),
            }
        }
        Ok(leagues)
    }

    /// Read the pages of FotMob club ids (through the cache) and extract dated
    /// transfers, squads, shirt numbers and captains. Clubs that could not be
    /// read are listed in the result, and too many of them fail the scrape.
    pub async fn fetch_clubs(
        &self,
        club_ids: &[i64],
        request: &ClubsRequest,
        now: DateTime<Utc>,
        progress: Option<ProgressFn<'_>>,
    ) -> Result<ScrapeResult, FotmobError> {
        let mut seen = HashSet::new();
        let targets: Vec<i64> = club_ids
            .iter()
            .copied()
            .filter(|id| *id > 0 && seen.insert(*id))
            .collect();
        if targets.is_empty() {
            return Err(FotmobError::Incomplete(
                "No FotMob club IDs requested".to_owned(),
            ));
        }
        let range = resolve_date_range(request.since.as_ref(), request.window, now.date_naive())?;
        let cache =
            TeamPayloadCache::new(self.options.cache_dir.as_deref(), self.options.cache_ttl);
        let run = ClubRun {
            cache: &cache,
            permits: Semaphore::new(self.options.club_concurrency.max(1)),
            range,
            now,
            total: targets.len(),
            done: AtomicUsize::new(0),
            gaps: Mutex::new(Vec::new()),
            progress,
            skip_match_formations: request.skip_match_formations,
            optional_clubs: request.optional_clubs,
        };
        let results = try_join_all(
            targets
                .iter()
                .map(|team_id| self.fetch_club(&run, *team_id)),
        )
        .await;
        cache.save();
        let results = results?;

        let mut out = ScrapeResult::default();
        let (mut transfers, mut pending, mut roster) = (Vec::new(), Vec::new(), Vec::new());
        for club in results.into_iter().flatten() {
            transfers.extend(club.transfers);
            pending.extend(club.pending);
            roster.extend(club.roster_updates);
            out.squad_snapshots.push(club.snapshot);
            out.captain_updates.extend(club.captains);
            out.club_pages.push(club.page);
        }
        drop_who_is_elsewhere(&mut out.squad_snapshots);
        out.unread_clubs = run
            .gaps
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        out.unread_clubs.sort_by_key(|club| club.team_id_fotmob);
        out.transfers = merge_transfers(transfers);
        out.roster_updates = merge_transfers(roster);
        out.pending_transfers = merge_transfers(pending);
        Ok(out)
    }
}
