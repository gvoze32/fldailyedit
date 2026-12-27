//! The update pipeline: validate → fetch → match → apply (in memory) →
//! verify → commit.
//!
//! [`run_update`] is the single entry point used by every front end. Each
//! stage observes the [`CancelToken`]; once the commit starts, cancellation is
//! ignored and the save is written atomically. A dry run goes through every
//! stage up to verification and writes nothing: no save, backup, log, report,
//! cache or lock file.

pub(crate) mod apply;
mod clubs;
pub(crate) mod commit;
pub(crate) mod context;
mod leagues;
mod lineups;
pub(crate) mod prepare;
mod records;
pub(crate) mod verify;
pub mod window;

use std::collections::BTreeSet;

use chrono::NaiveDate;
use fl_sources::dates::{parse_iso_datetime, previous_window_start};
use fl_sources::http::HttpClient;
use fl_sources::leagues::TeamLeague;
use fl_sources::model::{ClubPage, ScrapeResult};

use self::apply::{Applied, ApplyInput};
use self::clubs::{LivePages, SaveFacts};
use self::commit::{Account, Committed};
use self::context::Context;
use self::lineups::Lineups;
use self::prepare::{Prepared, fail};
use crate::api::{
    CancelToken, ChangeCounts, Environment, ErrorCode, Outcome, Progress, SkippedTransfer, Stage,
    UpdateError, UpdateParts, UpdateRequest, UpdateResult,
};
use crate::club_identity::NameResolution;
use crate::log::{self, LogRecord, TransferLog};
use crate::pages::PageCaches;
use crate::paths::StatePaths;
use crate::planning::{
    self, HistoryEntry, Plan, PlanInput, SkippedTransfer as PlannedSkip, sort_events,
};
use crate::report::{self, ClubChanges, FormationChange, SkippedRow, read_skipped, sort_skipped};
use crate::scrape::{Emit, SaveClub, ScrapePlan, Scraped, needs_club_pages, scrape};
use crate::services::Services;

/// Rounds of planning and applying one run may take before it stops and asks
/// for another run. A typical run settles in a few; the first run over a stale
/// save, whose live-squad coverage opens club by club, needs more.
const MAX_ROUNDS: usize = 16;

/// Progress sink handed through the stages.
pub(crate) struct Reporter<'a> {
    callback: &'a mut dyn FnMut(Progress),
}

impl<'a> Reporter<'a> {
    pub(crate) fn new(callback: &'a mut dyn FnMut(Progress)) -> Self {
        Self { callback }
    }

    pub(crate) fn emit(&mut self, progress: Progress) {
        (self.callback)(progress);
    }

    pub(crate) fn say(&mut self, stage: Stage, message: impl Into<String>) {
        self.emit(Progress {
            stage,
            message: message.into(),
            current: 0,
            total: 0,
        });
    }
}

/// Run one update with the production clock, network and game archives.
pub fn run_update(
    request: &UpdateRequest,
    env: &Environment,
    progress: &mut dyn FnMut(Progress),
    cancel: &CancelToken,
) -> Result<UpdateResult, UpdateError> {
    run_update_with(request, env, &Services::live(), progress, cancel)
}

/// Run one update with injected services (tests, offline replays).
pub fn run_update_with(
    request: &UpdateRequest,
    env: &Environment,
    services: &Services,
    progress: &mut dyn FnMut(Progress),
    cancel: &CancelToken,
) -> Result<UpdateResult, UpdateError> {
    let mut reporter = Reporter::new(progress);
    let paths = StatePaths::new(&env.state_dir);
    let mut run = Run::start(request, &paths, services, &mut reporter, cancel)?;
    let result = run.finish(request, &paths, services, &mut reporter, cancel);
    if result.is_ok() {
        reporter.say(Stage::Complete, "Update complete");
    }
    result
}

/// One update in flight.
struct Run {
    prepared: Prepared,
    context: Context,
    pages: PageCaches,
    /// What earlier updates did to this save, as far as it still shows.
    log: Vec<LogRecord>,
    /// See [`LogRecord::follows`].
    follows: Option<String>,
}

/// The first progress line of the fetch stage, naming what is fetched.
fn fetch_label(parts: &UpdateParts) -> String {
    if parts.transfers {
        return "Fetching transfers".to_owned();
    }
    let named = [
        (parts.formations, "formations"),
        (parts.tactics, "tactics"),
        (parts.shirt_numbers, "shirt numbers"),
        (parts.captains, "captains"),
    ];
    let wanted: Vec<&str> = named
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| *name)
        .collect();
    match wanted.as_slice() {
        [] if parts.lineups => "Fetching squads for lineups".to_owned(),
        [] => "Fetching league data".to_owned(),
        [only] => format!("Fetching {only}"),
        [rest @ .., last] => format!("Fetching {} and {last}", rest.join(", ")),
    }
}

fn failure(code: ErrorCode, stage: Stage, message: impl Into<String>) -> UpdateError {
    fail(code, stage, message)
}

impl Run {
    fn start(
        request: &UpdateRequest,
        paths: &StatePaths,
        services: &Services,
        reporter: &mut Reporter<'_>,
        cancel: &CancelToken,
    ) -> Result<Self, UpdateError> {
        reporter.say(Stage::Validating, "Validating the selected save");
        let mut prepared = prepare::prepare(request, reporter, cancel)?;
        cancel.check(Stage::Validating)?;
        let context = context::load(&mut prepared, request, services, paths, reporter, cancel)?;
        cancel.check(Stage::Validating)?;
        let pages = services.preview_pages.caches(paths, request.dry_run);
        let pages = pages.map_err(|error| {
            failure(
                ErrorCode::Internal,
                Stage::Fetching,
                format!("Could not create a scratch directory: {error}"),
            )
        })?;
        let mut log = TransferLog::new(paths.transfer_log()).read(Some(&prepared.scope), false);
        let undone = log::forget_undone_updates(&mut log, &context.clubs_of_players());
        let last = log.last().map(|record| record.timestamp.clone());
        let follows = undone.then(|| last.unwrap_or_default());
        if undone {
            reporter.say(
                Stage::Validating,
                "The save does not show the last update (restored or replaced?): doing it again",
            );
        }
        Ok(Self {
            prepared,
            context,
            pages,
            log,
            follows,
        })
    }

    fn finish(
        &mut self,
        request: &UpdateRequest,
        paths: &StatePaths,
        services: &Services,
        reporter: &mut Reporter<'_>,
        cancel: &CancelToken,
    ) -> Result<UpdateResult, UpdateError> {
        let mut warnings = std::mem::take(&mut self.context.warnings);

        // Fetch.
        reporter.say(Stage::Fetching, fetch_label(&request.parts));
        let (scraped, saw_everything) = self.fetch(request, paths, services, reporter, cancel)?;
        let Scraped {
            result: mut scraped,
            warnings: scrape_warnings,
        } = scraped;
        warnings.extend(scrape_warnings);
        cancel.check(Stage::Fetching)?;
        sort_events(&mut scraped.transfers);

        // Plan and apply, round after round, until nothing moves. Evidence
        // feeds on the roster it describes (a live squad's coverage gate
        // opens once its first registrations landed, a free agent's identity
        // follows his native metadata), so one pass over a save leaves work
        // that the next run would do. Settling here makes a rerun a no-op.
        let lineups_before = Lineups::of(&self.prepared.edit);
        let mut applied = Applied::default();
        let mut round_history: Vec<HistoryEntry> = Vec::new();
        let mut round = 0;
        let plan = loop {
            round += 1;
            if round > 1 {
                // A fresh run starts without a session, and so does this round:
                // what it finds must be what the next run would find.
                self.prepared.edit.reset_session();
                context::refresh(&mut self.context, &mut self.prepared);
            }
            reporter.say(
                Stage::Matching,
                match (round, request.parts.transfers) {
                    (1, true) => {
                        "Matching transfers with roster-aware identity verification".to_owned()
                    }
                    (1, false) => "Planning the selected updates from the live squads".to_owned(),
                    (_, _) => format!("Matching again on the updated rosters (round {round})"),
                },
            );
            cancel.check(Stage::Matching)?;
            if round == 1
                && !request.dry_run
                && let Err(error) = self.context.identity.save()
            {
                reporter.say(
                    Stage::Matching,
                    format!("⚠ Could not cache learned club identities: {error}"),
                );
            }
            let plan = self.plan(request, services, &scraped, &round_history, reporter);
            cancel.check(Stage::Matching)?;

            reporter.say(Stage::Applying, "Applying verified changes to the save");
            let result = {
                let input = ApplyInput {
                    plan: &plan,
                    scrape: &scraped,
                    matcher: &self.context.matcher,
                    native: &self.context.native,
                    club_ids: &self.context.club_ids,
                    threshold: self.context.threshold,
                    allow_overflow_release: request.allow_overflow_release,
                    dry_run: request.dry_run,
                    parts: request.parts,
                };
                apply::apply(&mut self.prepared.edit, &input, cancel, reporter)
            };
            let mut this_round = match result {
                Ok(this_round) => this_round,
                Err(error) => {
                    self.rollback();
                    return Err(error);
                }
            };
            warnings.extend(this_round.warnings.iter().cloned());
            for entry in &mut this_round.entries {
                // The next automatic run has to look at the rest.
                entry.window_neutral |= !saw_everything;
                entry.follows.clone_from(&self.follows);
            }
            cancel.check(Stage::Applying)?;

            let settled = !this_round.is_effective();
            if !settled {
                // The next round plans against this round's records, exactly as
                // a rerun reads them back from the log.
                let stamped = commit::log_records(
                    &this_round.entries,
                    &self.prepared.scope,
                    services.clock.now(),
                );
                round_history.extend(stamped.iter().map(history_entry));
            }
            applied.absorb(this_round);
            if settled {
                break plan;
            }
            if round == MAX_ROUNDS {
                let warning = format!(
                    "Updates were still arriving after {MAX_ROUNDS} rounds; run the update again to continue"
                );
                reporter.say(Stage::Applying, format!("⚠ {warning}"));
                warnings.push(warning);
                break plan;
            }
        };
        if round > 1 {
            reporter.say(
                Stage::Applying,
                format!("Settled after {round} rounds of changes"),
            );
        }

        // Promotion and relegation: the save's league structure, independent of
        // the transfer rounds above. Trouble reaching FotMob only warns.
        let mut changes = self.club_changes(&lineups_before, &applied);
        if request.parts.leagues {
            let known: Vec<TeamLeague> = scraped
                .club_pages
                .iter()
                .filter_map(ClubPage::league)
                .collect();
            match leagues::run(
                &mut self.prepared.edit,
                &self.context.identity,
                &known,
                &self.pages.teams,
                services,
                reporter,
                cancel,
                request.dry_run,
            ) {
                Ok(moved) => {
                    warnings.extend(moved.warnings);
                    applied.counts.league_moves =
                        u32::try_from(moved.moves.len()).unwrap_or(u32::MAX);
                    changes.leagues = moved.moves;
                }
                Err(error) => {
                    self.rollback();
                    return Err(error);
                }
            }
            cancel.check(Stage::Applying)?;
        }

        // Without the transfers only shirt numbers are changed, and refused.
        let unplanned: &[PlannedSkip] = if request.parts.transfers {
            &plan.skipped
        } else {
            &[]
        };
        let skipped = self.skipped_rows(unplanned.iter().chain(&applied.refused));
        let counts = applied.counts;

        if !applied.is_effective() {
            reporter.say(Stage::Applying, "No effective changes to apply");
            let undone = (skipped, saw_everything);
            return self.unchanged(request, paths, services, undone, counts, warnings, reporter);
        }

        // Verify.
        reporter.say(Stage::Verifying, "Verifying the modified save");
        self.verify(request, cancel)?;
        cancel.check(Stage::Verifying)?;

        if request.dry_run {
            return Ok(UpdateResult {
                target_path: request.target_path().to_path_buf(),
                outcome: Outcome::Preview,
                counts,
                skipped: public_skipped(&skipped),
                warnings,
                ..UpdateResult::default()
            });
        }

        // Commit.
        reporter.say(Stage::Committing, "Writing the updated save");
        let Committed {
            backup_path,
            written_sha256,
        } = commit::write_save(&mut self.prepared, paths, services.clock.now(), cancel)
            .inspect_err(|_| self.rollback())?;
        let account = Account {
            scope: &self.prepared.scope,
            entries: &applied.entries,
            changes: &changes,
            skipped: &skipped,
            parts: &request.parts,
            saw_everything,
            now: services.clock.now(),
        };
        let (report_paths, publish_warnings) = commit::publish_records(paths, &account);
        warnings.extend(publish_warnings);
        Ok(UpdateResult {
            target_path: request.target_path().to_path_buf(),
            outcome: Outcome::Updated,
            backup_path,
            written_sha256,
            counts,
            report_paths,
            skipped: public_skipped(&skipped),
            warnings,
        })
    }

    /// Whose formation and starting XI the rounds changed.
    fn club_changes(&self, lineups_before: &Lineups, applied: &Applied) -> ClubChanges {
        let context = &self.context;
        let club_name = |club: u32| {
            let name = context.matcher.team_name(club);
            name.map_or_else(|| format!("Team {club}"), str::to_owned)
        };
        let player_name = |player: u32| {
            let name = context.player_names.get(&player);
            name.cloned().unwrap_or_else(|| format!("Player {player}"))
        };
        let formations = applied.formations.iter();
        let formations = formations.map(|(&club, formation)| FormationChange {
            club: club_name(club),
            formation: formation.clone(),
        });
        let mut formations: Vec<FormationChange> = formations.collect();
        formations.sort_by(|a, b| a.club.cmp(&b.club));
        ClubChanges {
            lineups: Lineups::of(&self.prepared.edit).changes_since(
                lineups_before,
                club_name,
                player_name,
            ),
            formations,
            leagues: Vec::new(),
        }
    }

    /// Put the validated input bytes back (nothing was ever written to disk).
    fn rollback(&mut self) {
        self.prepared.edit.restore(self.prepared.baseline.clone());
    }

    fn verify(
        &mut self,
        request: &UpdateRequest,
        _cancel: &CancelToken,
    ) -> Result<(), UpdateError> {
        let (fresh, preserved) =
            verify::new_errors(&self.prepared.edit, &self.context.baseline_errors);
        if !fresh.is_empty() {
            self.rollback();
            return Err(verify::integrity_failure(&fresh, preserved));
        }
        let prepared = &self.prepared;
        verify::check_files_unchanged(
            &prepared.edit_path,
            &prepared.input_digest,
            request.target_path(),
            prepared.same_input_output,
            &prepared.output,
        )
        .inspect_err(|_| self.rollback())
    }

    /// The not-applied report outlives the run: it seeds the next run's window.
    #[allow(clippy::too_many_arguments)]
    fn unchanged(
        &self,
        request: &UpdateRequest,
        paths: &StatePaths,
        services: &Services,
        (skipped, saw_everything): (Vec<SkippedRow>, bool),
        counts: ChangeCounts,
        mut warnings: Vec<String>,
        reporter: &mut Reporter<'_>,
    ) -> Result<UpdateResult, UpdateError> {
        let report_paths = if request.dry_run {
            Vec::new()
        } else {
            let account = Account {
                scope: &self.prepared.scope,
                entries: &[],
                changes: &ClubChanges::default(),
                skipped: &skipped,
                parts: &request.parts,
                saw_everything,
                now: services.clock.now(),
            };
            commit::write_reports(paths, &account).unwrap_or_else(|error| {
                let warning = format!("Could not write the not-applied report: {error}");
                reporter.say(Stage::Complete, format!("⚠ {warning}"));
                warnings.push(warning);
                Vec::new()
            })
        };
        Ok(UpdateResult {
            target_path: request.target_path().to_path_buf(),
            outcome: Outcome::NoChanges,
            counts,
            report_paths,
            skipped: public_skipped(&skipped),
            warnings,
            ..UpdateResult::default()
        })
    }

    fn skipped_rows<'p>(&self, items: impl Iterator<Item = &'p PlannedSkip>) -> Vec<SkippedRow> {
        let scope = &self.prepared.scope;
        let mut rows: Vec<SkippedRow> = items.map(|item| skipped_row(item, scope)).collect();
        sort_skipped(&mut rows);
        rows
    }

    /// Previous run's window inputs → scope → providers. Tells as well whether
    /// all the transfers were seen that an automatic run would have looked at.
    fn fetch(
        &mut self,
        request: &UpdateRequest,
        paths: &StatePaths,
        services: &Services,
        reporter: &mut Reporter<'_>,
        cancel: &CancelToken,
    ) -> Result<(Scraped, bool), UpdateError> {
        let stage = Stage::Fetching;
        let now = services.clock.now();
        let today = now.date_naive();

        let requested = request
            .club
            .as_deref()
            .map(|text| self.requested_clubs(text))
            .transpose()?;
        if needs_club_pages(&request.parts) {
            let requested = requested.as_deref();
            let mut pages = LivePages {
                services,
                reporter,
                cancel,
                cache_dir: self.pages.teams.clone(),
                slugs: self.context.identity.slugs(),
                now,
            };
            self.settle_clubs(requested, &mut pages)?;
        }
        let club_filter = requested
            .map(|requested| self.fotmob_ids(&requested))
            .transpose()?;
        let save_since = self
            .prepared
            .same_input_output
            .then(|| self.save_since_date(paths, today));
        let scope =
            window::resolve_scope(&request.window, club_filter.is_some(), save_since, today);
        let due_since = save_since.unwrap_or_else(|| previous_window_start(today));
        let covers_all =
            request.parts.transfers && club_filter.is_none() && scope.covers(due_since, today);

        let mut bound: Vec<i64> = self
            .context
            .identity
            .entries()
            .iter()
            .map(|entry| entry.fotmob_id)
            .collect();
        bound.sort_unstable();
        bound.dedup();
        if club_filter.is_none() && bound.is_empty() && needs_club_pages(&request.parts) {
            return Err(failure(
                ErrorCode::FetchFailed,
                stage,
                "No save club is bound to a FotMob club; there is nothing to scrape",
            ));
        }

        let plan = ScrapePlan {
            scope,
            club_filter,
            bound_club_ids: bound,
            team_slugs: self.context.identity.slugs(),
            now,
            team_cache_dir: self.pages.teams.clone(),
            tactics_cache: self.pages.tactics.clone(),
            parts: request.parts,
        };
        let identity = &self.context.identity;
        let save_club = |name: &str| match identity.resolve_name(name) {
            NameResolution::Team(team) => Some(SaveClub {
                fotmob_id: identity.fotmob_for_pes(team),
            }),
            _ => None,
        };
        let scraped = drive(services, reporter, cancel, async |http, emit| {
            scrape(&http, &plan, &save_club, cancel, &emit).await
        })?;
        let read_all = !scraped.result.unread_clubs.iter().any(|club| club.exists);
        Ok((scraped, covers_all && read_all))
    }

    /// Settle which FotMob club each save club is, from the clubs' own pages.
    fn settle_clubs(
        &mut self,
        requested: Option<&[RequestedClub]>,
        pages: &mut LivePages<'_, '_>,
    ) -> Result<(), UpdateError> {
        let context = &mut self.context;
        let wanted = requested.map(|requested| {
            let team = |club: &RequestedClub| match club {
                RequestedClub::FotMob(id) => context.identity.pes_for_fotmob(*id),
                RequestedClub::Save { team, .. } => Some(*team),
            };
            requested.iter().filter_map(team).collect::<BTreeSet<u32>>()
        });
        let extra_ids: Vec<i64> = requested
            .into_iter()
            .flatten()
            .filter_map(|club| match club {
                RequestedClub::FotMob(id) => Some(*id),
                RequestedClub::Save { .. } => None,
            })
            .collect();
        let evidence = context
            .identity
            .prepare_rosters(&context.rosters, &context.player_names);
        let facts = SaveFacts {
            countries: &context.countries,
            divisions: self.prepared.edit.league_divisions(),
            evidence: &evidence,
        };
        let settled = clubs::settle(
            &mut context.identity,
            &facts,
            wanted.as_ref(),
            &extra_ids,
            pages,
        )?;
        for line in settled.lines(context.identity.save_clubs()) {
            pages.reporter.say(Stage::Fetching, line);
        }
        context.matcher.set_team_aliases(context.identity.aliases());
        Ok(())
    }

    /// `--club` values: FotMob ids or names of save clubs.
    fn requested_clubs(&self, text: &str) -> Result<Vec<RequestedClub>, UpdateError> {
        let identity = &self.context.identity;
        let mut requested: Vec<RequestedClub> = Vec::new();
        let mut unresolved: Vec<&str> = Vec::new();
        for club in text
            .split(',')
            .map(str::trim)
            .filter(|club| !club.is_empty())
        {
            if !club.is_empty() && club.chars().all(|c| c.is_ascii_digit()) {
                match club.parse::<i64>() {
                    Ok(id) => requested.push(RequestedClub::FotMob(id)),
                    Err(_) => unresolved.push(club),
                }
                continue;
            }
            let team =
                identity
                    .save_club_named(club)
                    .or_else(|| match identity.resolve_name(club) {
                        NameResolution::Team(team) => Some(team),
                        _ => None,
                    });
            match team {
                Some(team) => requested.push(RequestedClub::Save {
                    name: club.to_owned(),
                    team,
                }),
                None => unresolved.push(club),
            }
        }
        if unresolved.is_empty() {
            Ok(requested)
        } else {
            Err(unresolved_clubs(&unresolved))
        }
    }

    /// The FotMob ids of the clubs asked for.
    fn fotmob_ids(&self, requested: &[RequestedClub]) -> Result<Vec<i64>, UpdateError> {
        let mut ids: Vec<i64> = Vec::new();
        let mut unresolved: Vec<&str> = Vec::new();
        for club in requested {
            let id = match club {
                RequestedClub::FotMob(id) => Some(*id),
                RequestedClub::Save { team, .. } => self.context.identity.fotmob_for_pes(*team),
            };
            match (id, club) {
                (Some(id), _) if !ids.contains(&id) => ids.push(id),
                (None, RequestedClub::Save { name, .. }) => unresolved.push(name),
                _ => {}
            }
        }
        if unresolved.is_empty() {
            Ok(ids)
        } else {
            Err(unresolved_clubs(&unresolved))
        }
    }

    /// The save's own history decides where an automatic scrape starts.
    fn save_since_date(&self, paths: &StatePaths, today: NaiveDate) -> NaiveDate {
        let scope = &self.prepared.scope;
        let applied = window::applied_times(&self.log);
        let skipped_path = paths
            .reports_dir(scope)
            .join(report::SKIPPED_TRANSFERS_FILENAME);
        let pending: Vec<NaiveDate> = read_skipped(&skipped_path)
            .iter()
            .filter(|row| row.save_scope == *scope && row.relevant && row.retryable)
            .filter_map(|row| parse_iso_datetime(&row.date))
            .map(|date| date.date_naive())
            .collect();
        window::save_since_date(&applied, &pending, today)
    }

    /// Match and plan.
    fn plan(
        &self,
        request: &UpdateRequest,
        services: &Services,
        scraped: &ScrapeResult,
        round_history: &[HistoryEntry],
        reporter: &mut Reporter<'_>,
    ) -> Plan {
        let stage = Stage::Matching;
        let context = &self.context;

        let history: Vec<HistoryEntry> = self
            .log
            .iter()
            .map(history_entry)
            .chain(round_history.iter().cloned())
            .collect();
        let rosters = self.prepared.edit.rosters();
        let plan = planning::plan_transfers(&PlanInput {
            scrape: scraped,
            matcher: &context.matcher,
            club_identity: Some(&context.identity),
            threshold: context.threshold,
            rosters: &rosters,
            club_ids: &context.club_ids,
            history: &history,
            player_names: &context.player_names,
            overflow: &self.prepared.edit,
            allow_overflow_release: request.allow_overflow_release,
            today: services.clock.today(),
            squad_moves: request.parts.transfers,
        });
        if request.parts.transfers {
            let counts = plan.counts;
            reporter.say(
                stage,
                format!(
                    "Fully actionable: {} (club transfers: {}, departures: {}, signings: {}, shirt-number checks: {}); unmatched: {}",
                    counts.fully_actionable,
                    counts.club_transfers,
                    counts.departures,
                    counts.signings,
                    counts.shirt_checks,
                    counts.unmatched
                ),
            );
            let relevant = plan.skipped.iter().filter(|item| item.relevant).count();
            reporter.say(
                stage,
                format!(
                    "Not applied: {} transfers ({relevant} touch this save)",
                    plan.skipped.len()
                ),
            );
        }
        plan
    }
}

/// One club of `--club`.
enum RequestedClub {
    FotMob(i64),
    Save { name: String, team: u32 },
}

fn unresolved_clubs(names: &[&str]) -> UpdateError {
    failure(
        ErrorCode::FetchFailed,
        Stage::Fetching,
        format!(
            "Could not resolve requested clubs to FotMob IDs for this save: {} (use the FotMob team ID instead)",
            names.join(", ")
        ),
    )
}

fn history_entry(record: &LogRecord) -> HistoryEntry {
    let positive = |id: u32| (id > 0).then_some(id);
    HistoryEntry {
        player_id: positive(record.player_id),
        from_team_id: positive(record.from_team_id),
        to_team_id: positive(record.to_team_id),
        fotmob_player_id: record.fotmob_player_id.filter(|&id| id > 0),
        player_name: record.player_name.clone(),
        transfer_type: record.transfer_type.clone(),
        transfer_date: record.transfer_date.clone(),
        timestamp: record.timestamp.clone(),
    }
}

fn skipped_row(item: &PlannedSkip, scope: &str) -> SkippedRow {
    SkippedRow {
        player_name: item.player_name.clone(),
        from_team: item.from_team.clone(),
        to_team: item.to_team.clone(),
        date: item.date.clone(),
        source: item.source.clone(),
        reason: item.reason.clone(),
        detail: item.detail.clone(),
        relevant: item.relevant,
        fotmob_player_id: item.fotmob_player_id,
        candidates: item.candidates.clone(),
        retryable: item.retryable,
        save_scope: scope.to_owned(),
    }
}

fn public_skipped(rows: &[SkippedRow]) -> Vec<SkippedTransfer> {
    rows.iter()
        .map(|row| SkippedTransfer {
            player: row.player_name.clone(),
            from_club: row.from_team.clone(),
            to_club: row.to_team.clone(),
            date: (!row.date.is_empty()).then(|| row.date.clone()),
            transfer_type: String::new(),
            reason: row.reason.clone(),
            detail: row.detail.clone(),
            relevant: row.relevant,
        })
        .collect()
}

/// Drive async fetching from this synchronous call: progress events are
/// forwarded on the calling thread, and a cancel request aborts in-flight
/// requests and back-off waits.
fn drive<T>(
    services: &Services,
    reporter: &mut Reporter<'_>,
    cancel: &CancelToken,
    fetch: impl AsyncFnOnce(HttpClient, Emit) -> Result<T, UpdateError>,
) -> Result<T, UpdateError> {
    let stage = Stage::Fetching;
    let internal = |message: String| failure(ErrorCode::Internal, stage, message);
    let http = services.http_client(cancel, stage)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| internal(format!("Could not start the async runtime: {error}")))?;

    runtime.block_on(async {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let work = fetch(http, Emit(sender));
        tokio::pin!(work);
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                Some(event) = receiver.recv() => reporter.emit(event),
            }
        };
        while let Ok(event) = receiver.try_recv() {
            reporter.emit(event);
        }
        result
    })
}
