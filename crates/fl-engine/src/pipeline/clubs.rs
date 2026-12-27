//! Which FotMob club is each save club?
//!
//! The name pass of [`ClubIdentityIndex`] is a guess, and a wrong guess is
//! expensive: the save's Liverpool would be given the squad of Liverpool
//! Montevideo. So the page of every guessed club is read before anything is
//! planned, and compared with the save on three points:
//!
//! * the country the game itself gives the club,
//! * whether it is a women's team,
//! * how many players of its live squad sit on the club's roster.
//!
//! A binding the page contradicts is dropped. A club without a binding is then
//! looked for by name, in the league tables and transfers of the pages already
//! read and in FotMob's club list, and after that among the teams of its
//! country's leagues that are no save club yet. Its page has to pass the same
//! three points.
//!
//! Rosters count as the save was loaded. Once a run has moved players, a wrong
//! binding would only confirm itself.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use fl_sources::fotmob::{ClubsRequest, FotmobError, FotmobOptions, FotmobScraper};
use fl_sources::model::{ClubPage, PageTable, ScrapeResult, SquadSnapshot};
use fl_text::{TokenSetIndex, fuzz};

use super::{Reporter, drive};
use crate::api::{CancelToken, Stage, UpdateError};
use crate::club_identity::{
    ClubIdentityIndex, IdentityEntry, IdentitySource, MAX_CLUBS_OF_TELLING_WORD, RosterEvidence,
    overlap_proof,
};
use crate::club_names::{
    SharedPart, club_key, may_be_same_word, same_team, same_words, team_markers, telling_words,
};
use crate::scrape::fotmob_failure;
use crate::services::Services;

/// A page that was only read to see which club it is may be this old.
const GUESS_AGE: Duration = Duration::days(30);
/// Squads smaller than this say nothing about a club.
const MIN_SQUAD: usize = 11;
/// Recognized players that show a club whose name is similar as well.
const MIN_HITS_WITH_NAME: usize = 4;
/// Recognized players that show a club of the right country by themselves.
const MIN_HITS_WITH_COUNTRY: usize = 8;
/// A page showing this share of the save club's roster is its page, even while
/// other candidates could not be read. No reserve team gets near it.
const MIN_ROSTER_SHARE: f64 = 0.4;
/// The next save club must have at most a third of the best one's players.
const RUNNER_UP_FACTOR: usize = 3;
/// So many clubs of the very same name and country that share no player with
/// their page show that the save is an old one. In an up-to-date save there is
/// one at most, in one with a quarter of the players still at their club ten.
const MIN_STRANGERS: usize = 5;
/// Pages read per club when looking for it by name.
const GUESSES_PER_CLUB: usize = 5;
/// Similarity a name needs to be worth a look.
const SIMILAR_NAME: f64 = 80.0;
/// A league table belongs to the save when this share of its teams does.
const MIN_LEAGUE_SHARE: f64 = 1.0 / 3.0;
/// Save clubs of the same division whose pages supply the league table when
/// only a few clubs are wanted.
const MATES_PER_CLUB: usize = 3;
/// Unmatched clubs named in the progress line.
const NAMED_CLUBS: usize = 12;

/// What the save says about its clubs.
pub(crate) struct SaveFacts<'a> {
    /// FotMob's codes for the country of each club, where the game tells it.
    pub(crate) countries: &'a HashMap<u32, &'static [&'static str]>,
    pub(crate) divisions: &'a [Vec<u32>],
    /// The rosters as loaded.
    pub(crate) evidence: &'a RosterEvidence,
}

/// Why pages are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// The save's clubs, as far as known: the run needs them.
    Bound,
    /// Those of them that others dealt with: good to know for certain.
    Partner,
    /// Clubs that might be one of the save's.
    Guess,
}

/// Where club pages come from.
pub(crate) trait ClubPages {
    fn read(&mut self, ids: &[i64], reading: Reading) -> Result<ScrapeResult, UpdateError>;
}

/// What [`settle`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// Bindings a live squad confirmed.
    pub(crate) confirmed: usize,
    /// Save clubs whose binding turned out to be another club.
    pub(crate) corrected: BTreeSet<u32>,
    /// Save clubs that had no FotMob club and have one now.
    pub(crate) found: BTreeSet<u32>,
    /// Save clubs without a FotMob club.
    pub(crate) missing: BTreeSet<u32>,
}

impl Settled {
    /// One line per thing worth telling.
    pub(crate) fn lines(&self, names: &BTreeMap<u32, String>) -> Vec<String> {
        let list = |clubs: &BTreeSet<u32>| {
            let mut text: Vec<&str> = clubs
                .iter()
                .take(NAMED_CLUBS)
                .filter_map(|id| names.get(id).map(String::as_str))
                .collect();
            text.sort_unstable();
            let more = clubs.len().saturating_sub(NAMED_CLUBS);
            let rest = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            format!("{}{rest}", text.join(", "))
        };
        let mut lines = Vec::new();
        if self.confirmed > 0 {
            lines.push(format!(
                "Club identities confirmed from live squads: {}",
                self.confirmed
            ));
        }
        let corrected: BTreeSet<u32> = self.corrected.difference(&self.missing).copied().collect();
        if !corrected.is_empty() {
            lines.push(format!(
                "Matched to another FotMob club of the same name until now: {}",
                list(&corrected)
            ));
        }
        if !self.found.is_empty() {
            lines.push(format!(
                "Found the FotMob page of {} more clubs: {}",
                self.found.len(),
                list(&self.found)
            ));
        }
        if !self.missing.is_empty() {
            lines.push(format!(
                "Clubs without a FotMob page, left as they are: {}",
                list(&self.missing)
            ));
        }
        lines
    }
}

/// A club page that was read.
struct Club {
    page: ClubPage,
    /// Its live squad, or who played last.
    squad: Option<SquadSnapshot>,
    /// Save clubs that roster players of the squad, most first.
    hits: Vec<(u32, usize)>,
}

impl Club {
    fn id(&self) -> i64 {
        self.page.team_id_fotmob
    }

    fn hits_of(&self, team: u32) -> usize {
        self.hits
            .iter()
            .find(|(id, _)| *id == team)
            .map_or(0, |(_, count)| *count)
    }

    /// `team` rosters far more of the squad than any other save club.
    fn points_to(&self, team: u32) -> bool {
        let runner_up = self.hits.get(1).map_or(0, |hit| hit.1);
        self.hits
            .first()
            .is_some_and(|&(best, count)| best == team && count >= RUNNER_UP_FACTOR * runner_up)
    }

    fn proves(&self, team: u32) -> bool {
        overlap_proof(&self.hits).is_some_and(|(proven, _)| proven == team)
    }

    /// Not a leftover of FotMob's: it has players, or a league to play in.
    fn is_in_use(&self) -> bool {
        self.squad.is_some() || self.page.league_id.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameMatch {
    Different,
    /// They have a word in common, or one is the other's initials.
    Similar,
    /// Nothing but `FC`, punctuation and the order of the words apart.
    Equal,
}

/// What shows that a page is the one of a save club, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    /// Part of its name, which no other club of the country has. Only good
    /// once every candidate has been read.
    PartOfName,
    /// Its name and country.
    Name,
    /// The players of its live squad.
    Squad,
}

fn compare_names(own: &str, page: &ClubPage) -> NameMatch {
    let own = club_key(own);
    let compare = |other: String| {
        if same_words(&own, &other) {
            NameMatch::Equal
        } else if SharedPart::of(&own, &other).is_some() {
            NameMatch::Similar
        } else {
            NameMatch::Different
        }
    };
    keys_of(page)
        .map(compare)
        .max()
        .unwrap_or(NameMatch::Different)
}

/// The page's names as [`club_key`]s.
fn keys_of(page: &ClubPage) -> impl Iterator<Item = String> {
    [&page.name, &page.short_name]
        .into_iter()
        .map(|name| club_key(name))
        .filter(|key| !key.is_empty())
}

/// Everything read so far, and how it compares with the save.
struct Search<'a> {
    save: &'a SaveFacts<'a>,
    clubs: BTreeMap<i64, Club>,
    /// Guesses whose page could not be read.
    unread: HashSet<i64>,
    /// Ids of FotMob's list it has no club under (any more).
    gone: HashSet<i64>,
    /// See [`Search::looks_outdated`].
    is_outdated: bool,
}

impl Search<'_> {
    fn read(
        &mut self,
        ids: &[i64],
        reading: Reading,
        pages: &mut dyn ClubPages,
        identity: &mut ClubIdentityIndex,
    ) -> Result<(), UpdateError> {
        if ids.is_empty() {
            return Ok(());
        }
        let result = pages.read(ids, reading)?;
        let mut squads: HashMap<i64, SquadSnapshot> = result
            .squad_snapshots
            .into_iter()
            .map(|squad| (squad.team_id_fotmob, squad))
            .collect();
        for page in result.club_pages {
            identity.note_names(&page);
            let squad = squads
                .remove(&page.team_id_fotmob)
                .filter(|squad| squad.members.len() >= MIN_SQUAD);
            let hits = squad
                .as_ref()
                .map(|squad| self.save.evidence.hits(&squad.members))
                .unwrap_or_default();
            self.clubs
                .insert(page.team_id_fotmob, Club { page, squad, hits });
        }
        let gone = result.unread_clubs.iter().filter(|club| !club.exists);
        self.gone.extend(gone.map(|club| club.team_id_fotmob));
        let unread = ids
            .iter()
            .filter(|id| !self.clubs.contains_key(id) && !self.gone.contains(id));
        self.unread.extend(unread.copied());
        Ok(())
    }

    /// Whether the page is of a club from the save club's country: the club's
    /// own, or its league's (Swansea plays in England). `None`: not known.
    fn right_country(&self, team: u32, page: &ClubPage) -> Option<bool> {
        let codes = self.save.countries.get(&team)?;
        let league = page
            .tables
            .iter()
            .find(|table| Some(table.league_id) == page.league_id)
            .map(|table| table.country.as_str());
        let mut named = [Some(page.country.as_str()), league]
            .into_iter()
            .flatten()
            .filter(|country| !country.is_empty() && *country != "INT")
            .peekable();
        named.peek()?;
        Some(named.any(|country| codes.contains(&country)))
    }

    /// Whether the page can be this save club's at all.
    fn possible(&self, identity: &ClubIdentityIndex, team: u32, club: &Club) -> bool {
        let name = &identity.save_clubs()[&team];
        !(club.page.women && team_markers(name).is_empty())
            && same_team(name, &club.page.name)
            && self.right_country(team, &club.page) != Some(false)
    }

    /// Whether nobody of the page's live squad is on `team`'s roster, although
    /// both are known.
    fn shares_nobody(&self, team: u32, club: &Club) -> bool {
        club.squad.as_ref().is_some_and(|squad| squad.complete)
            && self.save.evidence.roster_size(team) >= MIN_SQUAD
            && club.hits_of(team) == 0
    }

    /// Whether the save is so old that even clubs of the very same name share
    /// no player with their page.
    fn looks_outdated(&self, identity: &ClubIdentityIndex) -> bool {
        let entries = identity.entries();
        let strangers = entries
            .iter()
            .filter_map(|entry| Some((entry.pes_team_id, self.clubs.get(&entry.fotmob_id)?)))
            .filter(|(team, club)| {
                let name = &identity.save_clubs()[team];
                compare_names(name, &club.page) == NameMatch::Equal
                    && self.right_country(*team, &club.page) == Some(true)
                    && self.shares_nobody(*team, club)
            });
        strangers.count() >= MIN_STRANGERS
    }

    /// Hold every binding against its page: take back the wrong ones, and
    /// learn what the live squads prove. Returns the bindings that look wrong
    /// but might be right; they are taken back too, until something better
    /// turns up or nothing does.
    fn check_bindings(
        &self,
        identity: &mut ClubIdentityIndex,
        settled: &mut Settled,
    ) -> Vec<IdentityEntry> {
        let mut doubtful = Vec::new();
        for entry in identity.entries() {
            let team = entry.pes_team_id;
            let name = &identity.save_clubs()[&team];
            if self.gone.contains(&entry.fotmob_id) {
                tracing::warn!("{name}: FotMob has no club {} any more", entry.fotmob_id);
                identity.deny(entry.fotmob_id, team);
                settled.corrected.insert(team);
                continue;
            }
            let Some(club) = self.clubs.get(&entry.fotmob_id) else {
                continue;
            };
            let wrong_sex = club.page.women && team_markers(name).is_empty();
            let wrong_country = self.right_country(team, &club.page) == Some(false);
            let stranger = compare_names(name, &club.page) != NameMatch::Equal
                && (self.shares_nobody(team, club) || !club.is_in_use());
            if !(wrong_sex || wrong_country || stranger) {
                continue;
            }
            tracing::warn!(
                "{name} does not look like FotMob club {} ({}, {}{}): {} shared players",
                entry.fotmob_id,
                club.page.name,
                club.page.country,
                if club.page.women { ", women" } else { "" },
                club.hits_of(team)
            );
            identity.deny(entry.fotmob_id, team);
            settled.corrected.insert(team);
            if !wrong_sex && (!wrong_country || club.proves(team)) {
                doubtful.push(entry);
            }
        }
        for club in self.clubs.values() {
            let Some(squad) = &club.squad else { continue };
            let Some((team, _)) = overlap_proof(&club.hits) else {
                continue;
            };
            if self.possible(identity, team, club) && identity.learn(squad, &club.hits).is_some() {
                settled.confirmed += 1;
            }
        }
        doubtful
    }

    /// The clubs of FotMob's list, and those the pages name: in league tables
    /// and in transfers.
    fn named_clubs(&self, identity: &ClubIdentityIndex) -> BTreeSet<(i64, String)> {
        let listed = identity
            .catalog()
            .map(|team| (team.fotmob_id, team.name.clone()));
        let pages = self.clubs.values().flat_map(|club| {
            let teams = club.page.tables.iter().flat_map(|table| &table.teams);
            club.page.partners.iter().chain(teams).cloned()
        });
        listed.chain(pages).collect()
    }

    /// The save clubs that the transfers of the `wanted` ones may name, but for
    /// those a live squad has shown already.
    fn partners(
        &self,
        identity: &ClubIdentityIndex,
        wanted: &BTreeSet<u32>,
        extra_ids: &[i64],
    ) -> BTreeSet<u32> {
        let pages = wanted
            .iter()
            .filter_map(|team| identity.fotmob_for_pes(*team));
        let named: BTreeSet<(i64, String)> = pages
            .chain(extra_ids.iter().copied())
            .filter_map(|id| self.clubs.get(&id))
            .flat_map(|club| &club.page.partners)
            .map(|(id, name)| (*id, club_key(name)))
            .collect();
        let shown: BTreeSet<u32> = identity.learned().values().copied().collect();
        let may_be_named = |team: &u32| {
            let own = identity.keys_of(*team);
            named.iter().any(|(id, key)| {
                identity.fotmob_for_pes(*team) == Some(*id)
                    || own.iter().any(|own| identity.may_be_one_club(key, own))
            })
        };
        let clubs = identity.save_clubs().keys().copied();
        clubs
            .filter(|team| !wanted.contains(team) && !shown.contains(team))
            .filter(may_be_named)
            .collect()
    }

    /// Clubs whose name resembles `team`'s, best first. A club of that very
    /// name in a league of its country leaves no need for others.
    fn by_name(&self, identity: &ClubIdentityIndex, team: u32, names: &NamedClubs) -> Vec<i64> {
        let name = &identity.save_clubs()[&team];
        let key = club_key(name);
        let open = |id: i64| {
            identity.pes_for_fotmob(id).is_none()
                && self
                    .clubs
                    .get(&id)
                    .is_none_or(|club| self.possible(identity, team, club))
        };
        let codes = self.save.countries.get(&team);
        let at_home: BTreeSet<i64> = self
            .clubs
            .values()
            .flat_map(|club| &club.page.tables)
            .filter(|table| codes.is_some_and(|codes| codes.contains(&table.country.as_str())))
            .flat_map(|table| &table.teams)
            .filter(|(id, other)| same_words(&key, &club_key(other)) && open(*id))
            .map(|(id, _)| *id)
            .collect();
        if !at_home.is_empty() {
            return at_home.into_iter().collect();
        }
        let mut found: HashMap<i64, (bool, f64)> = HashMap::new();
        for index in names.search(&key) {
            let (id, other) = &names.clubs[index];
            if open(*id) && same_team(name, other) {
                let other = &names.keys[index];
                let score = fuzz::token_set_ratio(&key, other);
                let held = found.entry(*id).or_default();
                held.0 |= same_words(&key, other);
                held.1 = held.1.max(score);
            }
        }
        let mut ranked: Vec<(i64, (bool, f64))> = found.into_iter().collect();
        ranked.sort_by(|(a, (a_equal, a_score)), (b, (b_equal, b_score))| {
            b_equal
                .cmp(a_equal)
                .then(b_score.total_cmp(a_score))
                .then(a.cmp(b))
        });
        ranked.truncate(GUESSES_PER_CLUB);
        ranked.into_iter().map(|(id, _)| id).collect()
    }

    /// The teams of the leagues the save knows in `team`'s country, by id.
    fn home_leagues(&self, identity: &ClubIdentityIndex, team: u32) -> BTreeMap<i64, &str> {
        let Some(codes) = self.save.countries.get(&team) else {
            return BTreeMap::new();
        };
        let is_known = |table: &&PageTable| {
            let is_bound = |(id, _): &&(i64, String)| identity.pes_for_fotmob(*id).is_some();
            let bound = table.teams.iter().filter(is_bound).count();
            bound as f64 >= MIN_LEAGUE_SHARE * table.teams.len() as f64
        };
        self.clubs
            .values()
            .flat_map(|club| &club.page.tables)
            .filter(|table| codes.contains(&table.country.as_str()))
            .filter(is_known)
            .flat_map(|table| &table.teams)
            .map(|(id, name)| (*id, name.as_str()))
            .collect()
    }

    /// Those of them that are no save club yet.
    fn by_league(&self, identity: &ClubIdentityIndex, team: u32) -> Vec<i64> {
        self.home_leagues(identity, team)
            .into_keys()
            .filter(|id| identity.pes_for_fotmob(*id).is_none())
            .collect()
    }

    /// Whether the club has part of its name in common with `team` and with no
    /// other club of the country: `Inter` and `Inter Milan`. No other means
    /// none in the save, and none in the leagues it knows; for a club of a
    /// lower league, none of all that were read. If both have more to their
    /// name (`Central Córdoba` and `Instituto Córdoba`), a player has to be at
    /// both as well.
    fn shares_name_alone(&self, identity: &ClubIdentityIndex, team: u32, club: &Club) -> bool {
        let own = club_key(&identity.save_clubs()[&team]);
        let country = self.save.countries.get(&team);
        let mates: Vec<String> = identity
            .save_clubs()
            .keys()
            .filter(|mate| **mate != team && self.save.countries.get(mate) == country)
            .flat_map(|mate| identity.keys_of(*mate))
            .collect();
        let leagues = self.home_leagues(identity, team);
        let in_lower_league = !leagues.contains_key(&club.id());
        let read = self
            .clubs
            .values()
            .filter(|other| in_lower_league && self.possible(identity, team, other))
            .filter(|other| self.right_country(team, &other.page) == Some(true))
            .flat_map(|other| keys_of(&other.page).map(|key| (other.id(), key)));
        let others: Vec<String> = leagues
            .iter()
            .map(|(id, name)| (*id, club_key(name)))
            .chain(read)
            .filter(|(id, _)| *id != club.id())
            .map(|(_, key)| key)
            .collect();
        keys_of(&club.page)
            .filter_map(|key| identity.telling_part(&own, &key))
            .filter(|part| part.is_whole_name || club.hits_of(team) > 0)
            .any(|part| !mates.iter().chain(&others).any(|key| part.is_in(key)))
    }

    /// The page of a club without a binding, and what shows it. `None` when
    /// no page stands out.
    fn pick(
        &self,
        identity: &ClubIdentityIndex,
        team: u32,
        guesses: &[i64],
        least: Evidence,
    ) -> Option<(&Club, Evidence)> {
        struct Choice<'a> {
            club: &'a Club,
            hits: usize,
            /// It plays in a league the save knows.
            in_league: bool,
            evidence: Evidence,
        }
        // A better page may be among the ones that did not open: then only
        // clear proof counts.
        let incomplete = guesses.iter().any(|id| self.unread.contains(id));
        let clear = MIN_HITS_WITH_COUNTRY
            .max((MIN_ROSTER_SHARE * self.save.evidence.roster_size(team) as f64).ceil() as usize);
        let leagues = self.home_leagues(identity, team);
        let mut choices: Vec<Choice<'_>> = self
            .clubs
            .values()
            .filter(|club| identity.pes_for_fotmob(club.id()).is_none())
            .filter(|club| self.possible(identity, team, club))
            .filter_map(|club| {
                let at_home = self.right_country(team, &club.page) == Some(true);
                let name = compare_names(&identity.save_clubs()[&team], &club.page);
                let hits = club.hits_of(team);
                let similar_name = name >= NameMatch::Similar;
                let many_at_home = hits >= MIN_HITS_WITH_COUNTRY && at_home;
                let similar_squad = (!incomplete || hits >= clear)
                    && club.points_to(team)
                    && (many_at_home || (hits >= MIN_HITS_WITH_NAME && similar_name));
                let evidence = if club.proves(team) || similar_squad {
                    Evidence::Squad
                } else if at_home && name == NameMatch::Equal {
                    Evidence::Name
                } else if at_home
                    && !incomplete
                    && (self.is_outdated || !self.shares_nobody(team, club))
                    && self.shares_name_alone(identity, team, club)
                {
                    Evidence::PartOfName
                } else {
                    return None;
                };
                Some(Choice {
                    club,
                    hits,
                    in_league: leagues.contains_key(&club.id()),
                    evidence,
                })
            })
            .filter(|choice| choice.evidence >= least)
            .collect();
        choices.sort_by_key(|choice| Reverse((choice.hits, choice.in_league)));
        let best = choices.first()?;
        if let Some(next) = choices.get(1) {
            let stands_out =
                best.hits >= 2 * next.hits.max(1) || (best.in_league && !next.in_league);
            if !stands_out {
                return None;
            }
        }
        Some((best.club, best.evidence))
    }

    /// Bind every club of `missing` a page stands out for, clearest first and
    /// down to the `least` evidence.
    fn adopt(
        &self,
        identity: &mut ClubIdentityIndex,
        missing: &mut BTreeSet<u32>,
        guesses: &HashMap<u32, Vec<i64>>,
        least: Evidence,
    ) {
        let steps = [Evidence::Squad, Evidence::Name, Evidence::PartOfName];
        for step in steps.into_iter().filter(|step| *step >= least) {
            for team in missing.clone() {
                let guesses = guesses.get(&team).map_or(&[][..], Vec::as_slice);
                let Some((club, evidence)) = self.pick(identity, team, guesses, least) else {
                    continue;
                };
                if evidence < step {
                    continue;
                }
                tracing::info!(
                    "{} is FotMob club {} ({}): {} shared players",
                    identity.save_clubs()[&team],
                    club.id(),
                    club.page.name,
                    club.hits_of(team)
                );
                let recognized: usize = club.hits.iter().map(|(_, count)| count).sum();
                let share = 100.0 * club.hits_of(team) as f64 / recognized as f64;
                let page = club.page.clone();
                identity.adopt(&page, team, (evidence == Evidence::Squad).then_some(share));
                missing.remove(&team);
            }
        }
    }
}

/// FotMob's clubs by all the names known for them, ready to be searched.
struct NamedClubs {
    clubs: Vec<(i64, String)>,
    /// Their [`club_key`]s, in the same order.
    keys: Vec<String>,
    index: TokenSetIndex,
    /// Clubs by each word that may tell them apart.
    by_word: HashMap<String, Vec<usize>>,
}

impl NamedClubs {
    fn new(clubs: BTreeSet<(i64, String)>) -> Self {
        let clubs: Vec<(i64, String)> = clubs.into_iter().collect();
        let keys: Vec<String> = clubs.iter().map(|(_, name)| club_key(name)).collect();
        let mut by_word: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, key) in keys.iter().enumerate() {
            for word in telling_words(key) {
                by_word.entry(word.to_owned()).or_default().push(index);
            }
        }
        Self {
            index: TokenSetIndex::new(keys.iter().map(String::as_str)),
            clubs,
            keys,
            by_word,
        }
    }

    /// Clubs whose name resembles `key`, or has a word of it that few have.
    fn search(&self, key: &str) -> BTreeSet<usize> {
        let mut found: BTreeSet<usize> = self
            .index
            .extract(key, SIMILAR_NAME)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        for word in telling_words(key) {
            let clubs: Vec<usize> = self
                .by_word
                .iter()
                .filter(|(other, _)| may_be_same_word(word, other))
                .flat_map(|(_, clubs)| clubs)
                .copied()
                .collect();
            let ids: HashSet<i64> = clubs.iter().map(|club| self.clubs[*club].0).collect();
            if ids.len() <= MAX_CLUBS_OF_TELLING_WORD {
                found.extend(clubs);
            }
        }
        found
    }
}

/// Settle which FotMob club each save club is: every club of the save, or
/// only `wanted` ones and those they dealt with.
pub(crate) fn settle(
    identity: &mut ClubIdentityIndex,
    save: &SaveFacts<'_>,
    wanted: Option<&BTreeSet<u32>>,
    extra_ids: &[i64],
    pages: &mut dyn ClubPages,
) -> Result<Settled, UpdateError> {
    let mut in_use = HashSet::new();
    let mut settle_these = |identity: &mut _, wanted, reading, extra_ids| {
        settle_these(
            identity,
            save,
            wanted,
            reading,
            extra_ids,
            pages,
            &mut in_use,
        )
    };
    let (mut settled, partners) = settle_these(identity, wanted, Reading::Bound, extra_ids)?;
    if !partners.is_empty() {
        // Whoever left for one of them would lose his club if FotMob's page of
        // it were taken for that of a club outside the save.
        let (more, _) = settle_these(identity, Some(&partners), Reading::Partner, &[])?;
        settled.confirmed += more.confirmed;
        settled
            .corrected
            .extend(more.corrected.difference(&more.missing));
        settled.found.extend(more.found);
    }
    for entry in identity.entries() {
        let is_proven = identity.learned().contains_key(&entry.fotmob_id);
        if !is_proven && !in_use.contains(&entry.fotmob_id) {
            identity.doubt(entry.pes_team_id);
        }
    }
    identity.rebuild_aliases();
    Ok(settled)
}

/// [`settle`] without the clubs the `wanted` ones dealt with. Returns those,
/// as far as no live squad has shown yet which FotMob clubs they are. Adds the
/// pages read that are of a club [in use](Club::is_in_use) to `in_use`.
fn settle_these(
    identity: &mut ClubIdentityIndex,
    save: &SaveFacts<'_>,
    wanted: Option<&BTreeSet<u32>>,
    reading: Reading,
    extra_ids: &[i64],
    pages: &mut dyn ClubPages,
    in_use: &mut HashSet<i64>,
) -> Result<(Settled, BTreeSet<u32>), UpdateError> {
    let is_wanted = |team: &u32| wanted.is_none_or(|wanted| wanted.contains(team));
    let unbound = |identity: &ClubIdentityIndex| -> BTreeSet<u32> {
        let clubs = identity.save_clubs().keys().copied();
        clubs
            .filter(is_wanted)
            .filter(|team| identity.fotmob_for_pes(*team).is_none())
            .collect()
    };
    let mut settled = Settled::default();
    let mut search = Search {
        save,
        clubs: BTreeMap::new(),
        unread: HashSet::new(),
        gone: HashSet::new(),
        is_outdated: false,
    };

    let without_any = unbound(identity);
    let before: HashMap<u32, i64> = identity
        .entries()
        .iter()
        .map(|entry| (entry.pes_team_id, entry.fotmob_id))
        .collect();
    let mut ids: Vec<i64> = identity
        .entries()
        .iter()
        .filter(|entry| is_wanted(&entry.pes_team_id))
        .map(|entry| entry.fotmob_id)
        .chain(extra_ids.iter().copied())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    search.read(&ids, reading, pages, identity)?;
    search.is_outdated = search.looks_outdated(identity);
    let doubtful = search.check_bindings(identity, &mut settled);

    let mut missing = unbound(identity);
    let mut guesses: HashMap<u32, Vec<i64>> = HashMap::new();
    search.adopt(identity, &mut missing, &guesses, Evidence::Name);
    if !missing.is_empty() && wanted.is_some() {
        let mates = division_mates(identity, save, &missing);
        search.read(&mates, Reading::Guess, pages, identity)?;
    }
    if !missing.is_empty() {
        let names = NamedClubs::new(search.named_clubs(identity));
        for least in [Evidence::Name, Evidence::PartOfName] {
            let by_name = least == Evidence::Name;
            let mut to_read = BTreeSet::new();
            for &team in &missing {
                let found = if by_name {
                    search.by_name(identity, team, &names)
                } else {
                    search.by_league(identity, team)
                };
                let found: Vec<i64> = found
                    .into_iter()
                    .filter(|id| {
                        !search.clubs.contains_key(id)
                            && !search.unread.contains(id)
                            && !search.gone.contains(id)
                    })
                    .collect();
                to_read.extend(found.iter().copied());
                guesses.entry(team).or_default().extend(found);
            }
            let to_read: Vec<i64> = to_read.into_iter().collect();
            search.read(&to_read, Reading::Guess, pages, identity)?;
            search.adopt(identity, &mut missing, &guesses, least);
        }
    }
    for entry in doubtful {
        let free = identity.pes_for_fotmob(entry.fotmob_id).is_none();
        if !missing.contains(&entry.pes_team_id) || !free {
            continue;
        }
        // Nothing better turned up: keep what there was.
        let club = &search.clubs[&entry.fotmob_id];
        let share = (entry.source == IdentitySource::SquadOverlap).then_some(entry.match_score);
        identity.adopt(&club.page, entry.pes_team_id, share);
        missing.remove(&entry.pes_team_id);
    }
    identity.rebuild_aliases();
    settled
        .corrected
        .retain(|team| identity.fotmob_for_pes(*team) != before.get(team).copied());
    let used = search.clubs.values().filter(|club| club.is_in_use());
    in_use.extend(used.map(Club::id));
    settled.found = without_any.difference(&missing).copied().collect();
    settled.missing = missing;
    let partners = wanted.map(|wanted| search.partners(identity, wanted, extra_ids));
    Ok((settled, partners.unwrap_or_default()))
}

/// A few bound clubs of the divisions `teams` play in; their pages carry the
/// league tables.
fn division_mates(
    identity: &ClubIdentityIndex,
    save: &SaveFacts<'_>,
    teams: &BTreeSet<u32>,
) -> Vec<i64> {
    let mut mates = BTreeSet::new();
    for team in teams {
        let country = save.countries.get(team);
        let near = save
            .divisions
            .iter()
            .filter(|division| division.contains(team))
            .flatten()
            .filter(|mate| save.countries.get(mate) == country)
            .filter_map(|mate| identity.fotmob_for_pes(*mate))
            .take(MATES_PER_CLUB);
        mates.extend(near);
    }
    mates.into_iter().collect()
}

/// Club pages from FotMob, through the club cache.
pub(crate) struct LivePages<'a, 'r> {
    pub(crate) services: &'a Services,
    pub(crate) reporter: &'a mut Reporter<'r>,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) cache_dir: PathBuf,
    pub(crate) slugs: HashMap<i64, String>,
    pub(crate) now: DateTime<Utc>,
}

impl ClubPages for LivePages<'_, '_> {
    fn read(&mut self, ids: &[i64], reading: Reading) -> Result<ScrapeResult, UpdateError> {
        self.cancel.check(Stage::Fetching)?;
        self.reporter.say(
            Stage::Fetching,
            match (reading, ids.len()) {
                (Reading::Guess, 1) => "Looking for the missing clubs on 1 FotMob page".to_owned(),
                (Reading::Guess, pages) => {
                    format!("Looking for the missing clubs on {pages} FotMob pages")
                }
                (_, 1) => "Checking 1 club against its FotMob page".to_owned(),
                (_, clubs) => format!("Checking {clubs} clubs against their FotMob pages"),
            },
        );
        let is_optional = reading != Reading::Bound;
        let defaults = FotmobOptions::default();
        let options = FotmobOptions {
            cache_dir: Some(self.cache_dir.clone()),
            cache_ttl: if is_optional {
                GUESS_AGE
            } else {
                defaults.cache_ttl
            },
            team_slugs: self.slugs.clone(),
            ..defaults
        };
        let request = ClubsRequest {
            skip_match_formations: true,
            optional_clubs: is_optional,
            ..ClubsRequest::default()
        };
        let now = self.now;
        drive(
            self.services,
            self.reporter,
            self.cancel,
            async |http, emit| {
                let progress =
                    |message: &str, index: usize, total: usize| emit.counted(message, index, total);
                let result = FotmobScraper::new(http, options)
                    .fetch_clubs(ids, &request, now, Some(&progress))
                    .await;
                match result {
                    Err(FotmobError::Incomplete(problem)) if is_optional => {
                        emit.say(format!("Stopped early: {problem}"));
                        Ok(ScrapeResult::default())
                    }
                    result => result.map_err(fotmob_failure),
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::club_identity::IdentityCache;
    use fl_sources::model::{SquadMember, UnreadClub};
    use fl_sources::team_index::TeamEntry;

    const ENG: &[&str] = &["ENG"];
    const ARG: &[&str] = &["ARG"];
    const ITA: &[&str] = &["ITA"];
    const CHI: &[&str] = &["CHI", "CHL"];

    /// `count` players only `team` has.
    fn players(team: u32, count: u32) -> Vec<(u32, String)> {
        // Letters only: the matcher would take numbered names for namesakes.
        let word = |mut n: u32| -> String {
            let mut word = String::new();
            for _ in 0..6 {
                word.push(char::from(b'a' + (n % 23) as u8));
                word.push(['a', 'e', 'i', 'o', 'u'][(n % 5) as usize]);
                n = n / 7 + 13 * n % 101;
            }
            word
        };
        (0..count)
            .map(|i| {
                let id = team * 100 + i;
                (id, format!("{} {}", word(id), word(id * 31 + 7)))
            })
            .collect()
    }

    fn entry(fotmob_id: i64, name: &str) -> TeamEntry {
        TeamEntry {
            fotmob_id,
            name: name.to_owned(),
            slug: name.to_lowercase().replace(' ', "-"),
            url: String::new(),
        }
    }

    /// FotMob as the test wants it: pages by id, and which were read.
    #[derive(Default)]
    struct FakePages {
        /// Ids FotMob answers "no such club" for.
        gone: Vec<i64>,
        /// The pages show who played last, but no squads.
        lineups_only: bool,
        clubs: BTreeMap<i64, (ClubPage, Vec<String>)>,
        reads: Vec<(Reading, Vec<i64>)>,
    }

    impl FakePages {
        fn add(&mut self, id: i64, name: &str, country: &str, squad: &[&[(u32, String)]]) {
            let page = ClubPage {
                team_id_fotmob: id,
                name: name.to_owned(),
                short_name: name.to_owned(),
                country: country.to_owned(),
                women: false,
                ..ClubPage::default()
            };
            let names = squad.iter().copied().flatten();
            let names = names.map(|(_, name)| name.clone()).collect();
            self.clubs.insert(id, (page, names));
        }

        fn page(&mut self, id: i64) -> &mut ClubPage {
            &mut self.clubs.get_mut(&id).unwrap().0
        }

        /// The league `id` plays in, listed on its page.
        fn table(&mut self, id: i64, country: &str, teams: &[(i64, &str)]) {
            let page = self.page(id);
            page.league_id = Some(1);
            page.tables = vec![PageTable {
                league_id: 1,
                country: country.to_owned(),
                teams: teams
                    .iter()
                    .map(|(id, name)| (*id, (*name).to_owned()))
                    .collect(),
            }];
        }
    }

    impl ClubPages for FakePages {
        fn read(&mut self, ids: &[i64], reading: Reading) -> Result<ScrapeResult, UpdateError> {
            self.reads.push((reading, ids.to_vec()));
            let mut result = ScrapeResult::default();
            for id in ids {
                let Some((page, names)) = self.clubs.get(id) else {
                    result.unread_clubs.push(UnreadClub {
                        team_id_fotmob: *id,
                        exists: !self.gone.contains(id),
                        reason: "no page".to_owned(),
                    });
                    continue;
                };
                result.club_pages.push(page.clone());
                if names.len() >= MIN_SQUAD {
                    result.squad_snapshots.push(SquadSnapshot {
                        club_name: page.name.clone(),
                        team_id_fotmob: *id,
                        members: names
                            .iter()
                            .map(|name| SquadMember {
                                player_name: name.clone(),
                                ..SquadMember::default()
                            })
                            .collect(),
                        source_url: String::new(),
                        complete: !self.lineups_only,
                        primary_league_id: None,
                        formation: None,
                        formation_source_url: String::new(),
                    });
                }
            }
            Ok(result)
        }
    }

    /// Save clubs `(id, name, country, players on the roster)`.
    struct World {
        identity: ClubIdentityIndex,
        countries: HashMap<u32, &'static [&'static str]>,
        divisions: Vec<Vec<u32>>,
        evidence: RosterEvidence,
        _dir: tempfile::TempDir,
    }

    type SaveClub<'a> = (u32, &'a str, &'static [&'static str], &'a [(u32, String)]);

    impl World {
        fn new(clubs: &[SaveClub<'_>], catalog: &[TeamEntry]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let names = clubs.iter().map(|c| (c.0, c.1.to_owned())).collect();
            let identity = ClubIdentityIndex::build(
                &names,
                catalog,
                IdentityCache::new(dir.path().join("cache.json"), "save".to_owned()),
            );
            let rosters = clubs
                .iter()
                .map(|c| (c.0, c.3.iter().map(|(id, _)| *id).collect()))
                .collect();
            let player_names = clubs.iter().flat_map(|c| c.3.iter().cloned()).collect();
            Self {
                evidence: identity.prepare_rosters(&rosters, &player_names),
                identity,
                countries: clubs
                    .iter()
                    .filter(|c| !c.2.is_empty())
                    .map(|c| (c.0, c.2))
                    .collect(),
                divisions: vec![clubs.iter().map(|c| c.0).collect()],
                _dir: dir,
            }
        }

        fn settle(&mut self, pages: &mut FakePages, wanted: Option<&[u32]>) -> Settled {
            let facts = SaveFacts {
                countries: &self.countries,
                divisions: &self.divisions,
                evidence: &self.evidence,
            };
            let wanted = wanted.map(|teams| teams.iter().copied().collect());
            settle(&mut self.identity, &facts, wanted.as_ref(), &[], pages).unwrap()
        }

        fn bound(&self) -> Vec<(u32, i64)> {
            let mut bound: Vec<(u32, i64)> = self
                .identity
                .entries()
                .iter()
                .map(|entry| (entry.pes_team_id, entry.fotmob_id))
                .collect();
            bound.sort_unstable();
            bound
        }
    }

    #[test]
    fn a_namesake_abroad_gives_way_to_the_club_in_the_right_league() {
        let (reds, blues) = (players(103, 20), players(104, 20));
        let mut world = World::new(
            &[
                (103, "Liverpool FC", ENG, &reds),
                (104, "Everton FC", ENG, &blues),
            ],
            // FotMob lists the Uruguayan club under the exact name.
            &[
                entry(2219, "Liverpool FC"),
                entry(8650, "Liverpool"),
                entry(8668, "Everton FC"),
            ],
        );
        assert_eq!(world.bound(), [(103, 2219), (104, 8668)]);
        let mut pages = FakePages::default();
        pages.add(2219, "Liverpool FC", "URU", &[]);
        pages.add(8650, "Liverpool", "ENG", &[&reds]);
        pages.add(8668, "Everton", "ENG", &[&blues]);
        pages.table(8668, "ENG", &[(8668, "Everton"), (8650, "Liverpool")]);

        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(103, 8650), (104, 8668)]);
        assert_eq!(settled.corrected, BTreeSet::from([103]));
        assert_eq!(settled.missing, BTreeSet::new());
        assert_eq!(
            pages.reads,
            [
                (Reading::Bound, vec![2219, 8668]),
                (Reading::Guess, vec![8650])
            ]
        );
        assert!(world.identity.is_denied(2219, 103));
        // Remembered for the next run, which starts from it.
        assert_eq!(world.identity.learned()[&8650], 103);
    }

    /// Only Real Madrid is asked for, but Como's page has to be the right one
    /// for the player who went there.
    #[test]
    fn the_clubs_a_wanted_club_dealt_with_are_settled_too() {
        const ITA: &[&str] = &["ITA"];
        let (madrid, como, turin) = (players(103, 20), players(104, 20), players(105, 20));
        let mut world = World::new(
            &[
                (103, "Real Madrid", &["ESP"], &madrid),
                (104, "Como 1907", ITA, &como),
                (105, "Torino", ITA, &turin),
            ],
            &[
                entry(8633, "Real Madrid"),
                entry(1802179, "Calcio Como 1907"),
                entry(10171, "Como"),
                entry(9804, "Torino"),
            ],
        );
        let wrong = (104, 1802179);
        assert_eq!(world.bound(), [(103, 8633), wrong, (105, 9804)]);
        let mut pages = FakePages::default();
        pages.add(8633, "Real Madrid", "ESP", &[&madrid]);
        pages.page(8633).partners = vec![(10171, "Como".to_owned())];
        pages.add(1802179, "Calcio Como 1907", "ITA", &[]);
        pages.page(1802179).women = true;
        pages.add(10171, "Como", "ITA", &[&como]);
        pages.add(9804, "Torino", "ITA", &[&turin]);

        let settled = world.settle(&mut pages, Some(&[103]));
        assert_eq!(world.bound(), [(103, 8633), (104, 10171), (105, 9804)]);
        assert_eq!(settled.corrected, BTreeSet::from([104]));
        // Nobody asked whether Torino's page is the right one.
        let mut checked = pages.reads.iter();
        assert_eq!(checked.next(), Some(&(Reading::Bound, vec![8633])));
        assert_eq!(checked.next(), Some(&(Reading::Partner, vec![1802179])));
        assert!(checked.all(|(reading, _)| *reading == Reading::Guess));

        // Como's squad has shown its page, so the next time it needs no look.
        pages.reads.clear();
        world.settle(&mut pages, Some(&[103]));
        assert_eq!(pages.reads, [(Reading::Bound, vec![8633])]);
    }

    #[test]
    fn a_guess_nothing_bears_out_leaves_the_club_in_doubt() {
        let como = players(103, 20);
        let world = |pages: &mut FakePages| {
            // FotMob lists the wrong one first.
            let mut world = World::new(
                &[(103, "Como", ITA, &como)],
                &[entry(1, "Como"), entry(2, "Como 1907")],
            );
            assert_eq!(world.bound(), [(103, 1)]);
            world.settle(pages, None);
            world
        };
        // Nobody can say that whoever joined the other one is outside the save.
        let right = Some(2);
        let mut nothing = FakePages::default();
        let found = world(&mut nothing);
        assert_eq!(found.bound(), [(103, 1)]);
        assert!(found.identity.may_be("Como 1907", right, 103));
        assert!(!found.identity.is_outside(2, "Como 1907"));

        // A page with nothing on it says no more than none.
        let mut empty = FakePages::default();
        empty.add(1, "Como", "ITA", &[]);
        let found = world(&mut empty);
        assert!(!found.identity.is_outside(2, "Como 1907"));

        let mut proven = FakePages::default();
        proven.add(1, "Como", "ITA", &[&como]);
        let found = world(&mut proven);
        assert!(!found.identity.may_be("Como 1907", right, 103));
        assert!(found.identity.is_outside(2, "Como 1907"));
    }

    /// FotMob's list has clubs nobody looks after: no players, no league.
    #[test]
    fn a_page_out_of_use_gives_way_unless_nothing_fits_better() {
        const USA: &[&str] = &["USA"];
        let louis = players(103, 20);
        let clubs: &[SaveClub<'_>] = &[(103, "St. Louis City SC", USA, &louis)];
        let (leftover, right) = (entry(1, "City Sc"), entry(2, "St Louis City"));
        let mut world = World::new(clubs, &[leftover.clone(), right]);
        assert_eq!(world.bound(), [(103, 1)]);
        let mut pages = FakePages::default();
        pages.add(1, "City SC", "USA", &[]);
        pages.add(2, "St. Louis City", "USA", &[&louis]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(103, 2)]);
        assert_eq!(settled.corrected, BTreeSet::from([103]));

        let mut world = World::new(clubs, &[leftover]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(103, 1)]);
        assert_eq!(settled, Settled::default());
    }

    #[test]
    fn a_save_already_filled_with_the_wrong_squad_heals() {
        let (own, foreign) = (players(103, 2), players(900, 18));
        let roster: Vec<_> = own.iter().chain(&foreign).cloned().collect();
        let real = players(700, 20);
        let mut world = World::new(
            &[(103, "Liverpool FC", ENG, &roster)],
            &[entry(2219, "Liverpool FC"), entry(8650, "Liverpool")],
        );
        let mut pages = FakePages::default();
        // The namesake's squad sits on the roster since an earlier update.
        pages.add(2219, "Liverpool FC", "URU", &[&foreign]);
        pages.add(8650, "Liverpool", "ENG", &[&real, &own]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(103, 8650)]);
    }

    #[test]
    fn a_foreign_binding_the_squad_proves_stays_when_nothing_fits_better() {
        let squad = players(5, 20);
        let mut world = World::new(
            &[(5, "Harbour Town", ENG, &squad)],
            &[entry(70, "Harbour Town")],
        );
        let mut pages = FakePages::default();
        pages.add(70, "Harbour Town", "NIR", &[&squad]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(5, 70)]);
        assert_eq!(settled.corrected, BTreeSet::new());
        assert!(!world.identity.is_denied(70, 5));
    }

    #[test]
    fn a_club_abroad_that_plays_in_the_right_league_stays() {
        let squad = players(6, 3);
        let mut world = World::new(
            &[(6, "Swansea City", ENG, &squad)],
            &[entry(10003, "Swansea City")],
        );
        let mut pages = FakePages::default();
        pages.add(10003, "Swansea City", "WAL", &[]);
        pages.table(10003, "ENG", &[(10003, "Swansea City")]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(6, 10003)]);
        assert_eq!(settled, Settled::default());
    }

    #[test]
    fn womens_teams_never_stand_in_for_the_club() {
        let squad = players(232, 20);
        let mut world = World::new(
            &[(232, "VfL Wolfsburg", &["GER"], &squad)],
            &[entry(394_121, "Vfl Wolfsburg"), entry(8721, "Wolfsburg")],
        );
        assert_eq!(world.bound(), [(232, 394_121)], "the exact name wins");
        let mut pages = FakePages::default();
        pages.add(394_121, "VfL Wolfsburg (W)", "GER", &[]);
        pages.page(394_121).women = true;
        pages.add(8721, "Wolfsburg", "GER", &[&squad]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(232, 8721)]);

        // Not even for want of a better one.
        let catalog = [entry(394_121, "Vfl Wolfsburg")];
        let clubs: [SaveClub<'_>; 1] = [(232, "VfL Wolfsburg", &["GER"], &squad)];
        let mut world = World::new(&clubs, &catalog);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), []);
    }

    #[test]
    fn a_club_under_another_name_is_found_in_its_league() {
        let (agf, fck) = (players(20, 20), players(21, 20));
        let mut world = World::new(
            &[
                (20, "Aarhus GF", &["DEN"], &agf),
                (21, "FC København", &["DEN"], &fck),
            ],
            &[entry(8391, "Fc Kobenhavn")],
        );
        let mut pages = FakePages::default();
        pages.add(8391, "FC København", "DEN", &[&fck]);
        let teams = [
            (8391, "FC København"),
            (8071, "AGF"),
            (8113, "FC Midtjylland"),
        ];
        pages.table(8391, "DEN", &teams);
        pages.add(8071, "AGF", "DEN", &[&agf]);
        pages.add(8113, "FC Midtjylland", "DEN", &[&players(22, 20)]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(20, 8071), (21, 8391)]);
        assert_eq!(settled.found, BTreeSet::from([20]));
        // A club nobody in the save is stays unbound.
        assert_eq!(world.identity.pes_for_fotmob(8113), None);
    }

    #[test]
    fn a_reserve_team_does_not_take_the_club_whose_page_did_not_open() {
        let squad = players(40, 25);
        let reserves = &squad[..5];
        let catalog = [
            entry(8634, "Barcelona"),
            entry(8635, "Barcelona"),
            entry(8636, "Barcelona Atletic"),
        ];
        let clubs: [SaveClub<'_>; 1] = [(40, "FC Barcelona", &["ESP"], &squad)];
        let mut world = World::new(&clubs, &catalog);
        assert_eq!(world.bound(), [], "two clubs of that name");
        let mut pages = FakePages::default();
        let youth = players(41, 15);
        pages.add(8636, "Barcelona Atlètic", "ESP", &[reserves, &youth]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), []);
        assert_eq!(settled.missing, BTreeSet::from([40]));

        // With the page of the club itself there is no doubt.
        let mut world = World::new(&clubs, &catalog);
        pages.add(8634, "Barcelona", "ESP", &[&squad]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(40, 8634)]);
    }

    #[test]
    fn a_page_with_much_of_the_roster_needs_no_other_page() {
        const BRA: &[&str] = &["BRA"];
        let squad = players(60, 24);
        let elsewhere: Vec<Vec<(u32, String)>> = (61..64).map(|club| players(club, 3)).collect();
        let clubs: [SaveClub<'_>; 4] = [
            (60, "EC Vitória", BRA, &squad),
            (61, "Remo", BRA, &elsewhere[0]),
            (62, "Santos", BRA, &elsewhere[1]),
            (63, "Bahia", BRA, &elsewhere[2]),
        ];
        let catalog = [entry(7733, "Vitoria"), entry(7734, "Vitoria")];
        // Page 7734 never opens: FotMob fails, or no longer has that club.
        let settle = |known: usize, gone: &[i64]| {
            let mut world = World::new(&clubs, &catalog);
            let mut pages = FakePages {
                gone: gone.to_vec(),
                ..FakePages::default()
            };
            let mut squad = vec![&squad[..known]];
            squad.extend(elsewhere.iter().map(Vec::as_slice));
            pages.add(7733, "Vitória", "BRA", &squad);
            world.settle(&mut pages, None);
            world.identity.fotmob_for_pes(60)
        };
        assert_eq!(settle(10, &[]), Some(7733));
        assert_eq!(settle(9, &[]), None, "less than two fifths of the roster");
        assert_eq!(settle(9, &[7734]), Some(7733), "there is no other page");
    }

    /// Whether `Kifisias` gets the page of `name` in `country`, whose squad has
    /// `own` of its players and so many of the `others`'.
    fn recognizes(name: &str, country: &str, own: usize, others: &[usize]) -> bool {
        const GRE: &[&str] = &["GRE"];
        let squads: Vec<_> = (70..74).map(|club| players(club, 24)).collect();
        let clubs: Vec<SaveClub<'_>> = (70..)
            .zip(["Kifisias", "Larisa", "Volos", "Levadiakos"])
            .zip(&squads)
            .map(|((id, name), squad)| (id, name, GRE, &squad[..]))
            .collect();
        // Two of that name: neither is bound before its page is read.
        let catalog = [entry(488_099, "Kifisia"), entry(488_100, "Kifisia")];
        let mut world = World::new(&clubs, &catalog);
        let mut pages = FakePages {
            gone: vec![488_100],
            ..FakePages::default()
        };
        let strangers = players(80, 12);
        let mut squad = vec![&strangers[..], &squads[0][..own]];
        let others = others.iter().zip(&squads[1..]);
        squad.extend(others.map(|(&count, squad)| &squad[..count]));
        pages.add(488_099, name, country, &squad);
        world.settle(&mut pages, None);
        world.identity.fotmob_for_pes(70).is_some()
    }

    #[test]
    fn how_many_players_show_a_club_depends_on_its_name_and_country() {
        // Under another name.
        assert!(recognizes("Panathinaikos", "", 11, &[]));
        assert!(!recognizes("Panathinaikos", "", 8, &[2, 2, 2]));
        assert!(recognizes("Panathinaikos", "GRE", 8, &[2, 2, 2]));
        assert!(!recognizes("Panathinaikos", "GRE", 7, &[2, 2]));
        assert!(!recognizes("Panathinaikos", "GRE", 8, &[3]));
        // Under a similar name.
        assert!(recognizes("Kifisia FC", "", 4, &[1]));
        assert!(!recognizes("Kifisia FC", "", 3, &[1]));
        assert!(!recognizes("Kifisia FC", "", 4, &[2]));
        assert!(!recognizes("Kifisia FC", "", 4, &[12]));
        // Abroad it is another club, whoever plays there.
        assert!(!recognizes("Kifisia FC", "CYP", 20, &[]));
    }

    #[test]
    fn of_two_clubs_the_one_with_far_more_of_the_players_is_it() {
        let squad = players(51, 24);
        let bound = |first: usize, second: usize| {
            let clubs: [SaveClub<'_>; 1] = [(51, "CD Everton", CHI, &squad)];
            let catalog = [entry(60, "Everton"), entry(61, "Everton")];
            let mut world = World::new(&clubs, &catalog);
            let mut pages = FakePages::default();
            let strangers = players(80, 12);
            pages.add(60, "Everton", "CHI", &[&strangers, &squad[..first]]);
            pages.add(61, "Everton", "CHI", &[&strangers, &squad[..second]]);
            world.settle(&mut pages, None);
            world.identity.fotmob_for_pes(51)
        };
        assert_eq!(bound(5, 2), Some(60));
        assert_eq!(bound(2, 5), Some(61));
        assert_eq!(bound(5, 3), None);
    }

    /// `Harbour Town` is matched to the page of `name`. None of its players
    /// are there, but four of them at Harbour Rovers. Returns the page it ends
    /// up with, and whether that is told as a correction.
    fn rebound(name: &str, roster: usize, has_squad: bool) -> (Option<i64>, bool) {
        let own = players(5, 20);
        let clubs: [SaveClub<'_>; 1] = [(5, "Harbour Town", ENG, &own[..roster])];
        let mut world = World::new(&clubs, &[entry(71, "Harbour Rovers")]);
        let mut pages = FakePages::default();
        let strangers = players(80, 20);
        let squad = if has_squad { &strangers[..] } else { &[] };
        pages.add(70, name, "ENG", &[squad]);
        pages.table(70, "ENG", &[(70, name)]);
        pages.add(71, "Harbour Rovers", "ENG", &[&players(81, 12), &own[..4]]);
        world.identity.adopt(pages.page(70), 5, None);
        world.identity.rebuild_aliases();
        let settled = world.settle(&mut pages, None);
        let is_corrected = settled.corrected.contains(&5);
        (world.identity.fotmob_for_pes(5), is_corrected)
    }

    #[test]
    fn a_club_that_shares_no_player_gives_way_to_one_that_does() {
        assert_eq!(rebound("Harbour Rangers", 20, true), (Some(71), true));
        // Unless it has the very name, or there is no squad to compare.
        assert_eq!(rebound("Harbour Town", 20, true), (Some(70), false));
        assert_eq!(rebound("Harbour Rangers", 10, true), (Some(70), false));
        assert_eq!(rebound("Harbour Rangers", 20, false), (Some(70), false));
    }

    #[test]
    fn a_club_in_doubt_does_not_take_its_page_back_from_the_one_it_belongs_to() {
        let (town, ashford) = (players(5, 20), players(6, 20));
        let clubs: [SaveClub<'_>; 2] = [
            (5, "Harbour Town", ENG, &town),
            (6, "Ashford", ENG, &ashford),
        ];
        let mut world = World::new(&clubs, &[]);
        let mut pages = FakePages::default();
        pages.add(70, "Harbour Rangers", "ENG", &[&ashford]);
        world.identity.adopt(pages.page(70), 5, None);
        world.identity.rebuild_aliases();
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(6, 70)]);
        assert_eq!(settled.missing, BTreeSet::from([5]));
    }

    /// An earlier update gave Liverpool the squad of Liverpool Montevideo,
    /// which is in the save as well.
    #[test]
    fn a_club_abroad_is_not_moved_to_the_roster_its_squad_was_put_on() {
        const URU: &[&str] = &["URU"];
        let (few, squad) = (players(900, 5), players(901, 20));
        let clubs: [SaveClub<'_>; 2] = [
            (103, "Liverpool FC", ENG, &squad),
            (900, "Liverpool Montevideo", URU, &few),
        ];
        let mut world = World::new(&clubs, &[entry(2219, "Liverpool Montevideo")]);
        let mut pages = FakePages::default();
        pages.add(2219, "Liverpool", "URU", &[&squad]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(900, 2219)]);
    }

    #[test]
    fn a_page_without_a_country_says_nothing_about_it() {
        for country in ["INT", ""] {
            let clubs: [SaveClub<'_>; 1] = [(5, "Harbour Town", ENG, &[])];
            let mut world = World::new(&clubs, &[entry(70, "Harbour Town")]);
            let mut pages = FakePages::default();
            pages.add(70, "Harbour Town", country, &[]);
            world.settle(&mut pages, None);
            assert_eq!(world.bound(), [(5, 70)], "no reason to drop it");

            // And none to choose it.
            let catalog = [entry(70, "Harbour Town"), entry(71, "Harbour Town")];
            let mut world = World::new(&clubs, &catalog);
            world.settle(&mut pages, None);
            assert_eq!(world.bound(), []);
        }
    }

    #[test]
    fn the_players_decide_before_the_name() {
        let squad = players(2, 20);
        let clubs: [SaveClub<'_>; 2] = [(1, "Inter", ITA, &[]), (2, "Nerazzurri", ITA, &squad)];
        let mut world = World::new(&clubs, &[entry(11, "Inter"), entry(12, "Inter")]);
        let mut pages = FakePages {
            gone: vec![12],
            ..FakePages::default()
        };
        pages.add(11, "Inter", "ITA", &[&squad]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(2, 11)]);
    }

    #[test]
    fn a_club_whose_page_is_gone_is_looked_for_again() {
        let squad = players(60, 20);
        let clubs: [SaveClub<'_>; 1] = [(60, "Real Madrid", &["ESP"], &squad)];
        let catalog = [
            entry(1, "Real Madrid"),
            entry(2, "Real Madrid Club de Fútbol"),
        ];
        let settle = |is_elsewhere: bool| {
            let mut world = World::new(&clubs, &catalog);
            assert_eq!(world.bound(), [(60, 1)]);
            let mut pages = FakePages {
                gone: vec![1],
                ..FakePages::default()
            };
            if is_elsewhere {
                pages.add(2, "Real Madrid", "ESP", &[&squad]);
            }
            let settled = world.settle(&mut pages, None);
            (world.bound(), settled.lines(world.identity.save_clubs()))
        };
        assert_eq!(settle(true).0, [(60, 2)]);
        let (bound, lines) = settle(false);
        assert_eq!(bound, []);
        assert_eq!(
            lines,
            ["Clubs without a FotMob page, left as they are: Real Madrid"]
        );
    }

    /// None of the few who played last on the roster is no sign of another club.
    #[test]
    fn who_played_last_shows_a_club_but_does_not_disprove_it() {
        const UKR: &[&str] = &["UKR"];
        let squad = players(61, 20);
        let strangers = players(80, 12);
        let clubs: [SaveClub<'_>; 1] = [(61, "Dynamo Kyiv", UKR, &squad)];
        let catalog = [entry(5, "Dynamo Kyiv"), entry(6, "Dynamo Kyiv 1927")];
        let settle = |played: &[(u32, String)], lineups_only: bool| {
            let mut world = World::new(&clubs, &catalog);
            assert_eq!(world.bound(), [(61, 5)]);
            let mut pages = FakePages {
                lineups_only,
                ..FakePages::default()
            };
            pages.add(5, "Dynamo Kiew", "UKR", &[played]);
            pages.add(6, "Dynamo Kyiv", "UKR", &[]);
            let settled = world.settle(&mut pages, None);
            (world.bound(), settled.confirmed)
        };
        assert_eq!(settle(&squad[..12], true), (vec![(61, 5)], 1));
        assert_eq!(settle(&strangers, true), (vec![(61, 5)], 0));
        assert_eq!(settle(&strangers, false), (vec![(61, 6)], 0));
    }

    #[test]
    fn a_name_needs_the_right_country_or_a_squad() {
        // An old save: nobody of today's squad is on the roster any more.
        let old = players(50, 20);
        let clubs: [SaveClub<'_>; 2] = [
            (50, "CA River Plate", ARG, &old),
            (51, "CD Everton", CHI, &[]),
        ];
        let catalog = [
            entry(5952, "River Plate"),
            entry(10076, "River Plate"),
            entry(8668, "Everton"),
        ];
        let mut world = World::new(&clubs, &catalog);
        let mut pages = FakePages::default();
        pages.add(5952, "River Plate", "URU", &[]);
        pages.add(10076, "CA River Plate", "ARG", &[&players(60, 20)]);
        pages.add(8668, "Everton", "ENG", &[&players(61, 20)]);
        let settled = world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(50, 10076)]);
        assert_eq!(settled.missing, BTreeSet::from([51]));
        // Bound by its name only, so not worth remembering.
        assert!(world.identity.learned().is_empty());
    }

    const GRE: &[&str] = &["GRE"];
    const POR: &[&str] = &["POR"];

    /// A save without players, and what FotMob knows: `league` is one the save
    /// has clubs of, `others` are only on FotMob's list (`(W)`: which does not
    /// say that it is a women's team).
    fn nameless(
        save: &[(u32, &str, &'static [&'static str])],
        league: &[(i64, &str)],
        others: &[(i64, &str, &str)],
    ) -> (World, FakePages) {
        let country = save[0].2;
        let clubs: Vec<SaveClub<'_>> = save
            .iter()
            .map(|(id, name, country)| (*id, *name, *country, &[][..]))
            .collect();
        // Of the league, the list has the clubs of the very same name.
        let same = |name: &str| save.iter().any(|(_, own, _)| *own == name);
        let listed = league.iter().filter(|(_, name)| same(name));
        let catalog: Vec<TeamEntry> = listed
            .map(|(id, name)| entry(*id, name))
            .chain(
                others
                    .iter()
                    .map(|(id, name, _)| entry(*id, name.trim_end_matches(" (W)"))),
            )
            .collect();
        let mut pages = FakePages::default();
        for (id, name) in league {
            pages.add(*id, name, country[0], &[]);
            pages.table(*id, country[0], league);
        }
        for (id, name, country) in others {
            pages.add(*id, name, country, &[]);
            pages.page(*id).women = name.ends_with(" (W)");
        }
        (World::new(&clubs, &catalog), pages)
    }

    fn bound_by_name(
        save: &[(u32, &str, &'static [&'static str])],
        league: &[(i64, &str)],
        others: &[(i64, &str, &str)],
    ) -> Vec<(u32, i64)> {
        let (mut world, mut pages) = nameless(save, league, others);
        world.settle(&mut pages, None);
        world.bound()
    }

    /// The pages read as guesses.
    fn guessed(
        save: &[(u32, &str, &'static [&'static str])],
        league: &[(i64, &str)],
        others: &[(i64, &str, &str)],
    ) -> Vec<i64> {
        let (mut world, mut pages) = nameless(save, league, others);
        world.settle(&mut pages, None);
        let guesses = pages.reads.into_iter();
        let guesses = guesses.filter(|(reading, _)| *reading == Reading::Guess);
        guesses.flat_map(|(_, ids)| ids).collect()
    }

    #[test]
    fn part_of_a_name_is_enough_if_no_other_club_at_home_has_it() {
        let league = [(11, "Inter"), (13, "Juventus"), (14, "Roma")];
        let mut save = vec![
            (1, "Inter Milan", ITA),
            (3, "Juventus", ITA),
            (4, "Roma", ITA),
        ];
        let all = [(1, 11), (3, 13), (4, 14)];
        assert_eq!(bound_by_name(&save, &league, &[]), all);
        // In a lower league or abroad there may be others.
        let lower = [(15, "Inter Sangiovannese", "ITA")];
        assert_eq!(bound_by_name(&save, &league, &lower), all);
        save.push((2, "Internacional", &["BRA"]));
        assert_eq!(bound_by_name(&save, &league, &[]), all);

        // Another club of the save has as much of it, or another of the league.
        save[3].2 = ITA;
        assert_eq!(bound_by_name(&save, &league, &[]), all[1..]);
        save.pop();
        let mut league = league.to_vec();
        league.push((12, "Internapoli"));
        assert_eq!(bound_by_name(&save, &league, &[]), all[1..]);
    }

    #[test]
    fn a_club_that_plays_in_no_known_league_is_found_as_well() {
        let save = [(1, "AE Larisa", GRE), (2, "Olympiacos", GRE)];
        let league = [(12, "Olympiacos")];
        let larissa = (11, "Larissa", "GRE");
        let both = [(1, 11), (2, 12)];
        assert_eq!(bound_by_name(&save, &league, &[larissa]), both);
        // The country is not known, or a namesake was read.
        for others in [
            &[(11, "Larissa", "")][..],
            &[larissa, (15, "Apollon Larissa", "GRE")],
        ] {
            assert_eq!(bound_by_name(&save, &league, others), both[1..]);
        }
        // Other teams of that name are no namesakes: abroad, a selection, the
        // women's or another one of the club.
        for other in [
            (15, "Apollon Larissa", "CYP"),
            (15, "Larissa", "INT"),
            (15, "Larissa (W)", "GRE"),
            (15, "Larissa U19", "GRE"),
        ] {
            let bound = bound_by_name(&save, &league, &[larissa, other]);
            assert_eq!(bound, both, "{other:?}");
        }
    }

    #[test]
    fn neither_the_women_nor_the_youth_are_the_club() {
        // Two of that name on the list, one of which FotMob has no page of.
        let catalog = [entry(11, "Larissa"), entry(12, "Larissa")];
        for (name, women) in [
            ("Larissa (W)", false),
            ("Larissa", true),
            ("Larissa U19", false),
        ] {
            let mut world = World::new(&[(1, "Larissa", GRE, &[])], &catalog);
            let mut pages = FakePages {
                gone: vec![12],
                ..FakePages::default()
            };
            pages.add(11, name, "GRE", &[]);
            pages.page(11).women = women;
            pages.page(11).short_name = "Larissa".to_owned();
            world.settle(&mut pages, None);
            assert_eq!(world.bound(), [], "{name}");
        }
    }

    #[test]
    fn a_club_of_a_known_league_comes_before_one_of_another() {
        let save = [(1, "CA San Lorenzo Almagro", ARG), (2, "Lanús", ARG)];
        let league = [(11, "San Lorenzo"), (12, "Lanús")];
        let others = [(10, "Almagro", "ARG"), (11, "San Lorenzo", "ARG")];
        assert_eq!(bound_by_name(&save, &league, &others), [(1, 11), (2, 12)]);
        // As good as each other.
        assert_eq!(bound_by_name(&save, &league[1..], &others), [(2, 12)]);
    }

    /// No name leads to the page of AGF, only the league does. (Were there one
    /// `Aarhus` only, the list alone would settle it.)
    #[test]
    fn a_part_of_a_name_decides_only_once_every_page_is_read() {
        const DEN: &[&str] = &["DEN"];
        let save = [(1, "Aarhus GF", DEN), (2, "Brøndby IF", DEN)];
        let league = [(11, "AGF"), (12, "Brøndby IF")];
        let others = [(10, "Aarhus", "DEN"), (16, "Aarhus", "SWE")];
        assert_eq!(bound_by_name(&save, &league, &others), [(1, 11), (2, 12)]);
    }

    #[test]
    fn a_club_of_the_same_name_abroad_does_not_end_the_search() {
        let save = [
            (1, "CD Nacional", POR),
            (2, "Benfica", POR),
            (3, "Peñarol", &["URU"]),
        ];
        let others = [(13, "Peñarol", "URU"), (11, "Nacional Madeira", "POR")];
        let (mut world, mut pages) = nameless(&save, &[(12, "Benfica")], &others);
        pages.add(15, "Nacional", "URU", &[]);
        pages.table(13, "URU", &[(13, "Peñarol"), (15, "Nacional")]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(1, 11), (2, 12), (3, 13)]);
    }

    #[test]
    fn no_more_pages_are_read_than_needed() {
        // A club of that very name plays at home.
        let save = [(1, "River Plate", ARG), (2, "Lanús", ARG)];
        let league = [(11, "River Plate FC"), (12, "Lanús")];
        let others = [
            (10, "River Plate Montevideo", "URU"),
            (16, "River Plate Asunción", "PAR"),
        ];
        assert_eq!(guessed(&save, &league, &others), [11]);

        // Not the youth, which would leave no room for the club itself.
        let youth: Vec<String> = (15..23).map(|age| format!("Inter Milan U{age}")).collect();
        let mut others: Vec<_> = (20..)
            .zip(&youth)
            .map(|(id, name)| (id, name.as_str(), "ITA"))
            .collect();
        others.extend([(40, "Inter", "ITA"), (41, "Inter", "FIN")]);
        let save = [(1, "Inter Milan", ITA)];
        assert_eq!(guessed(&save, &[], &others), [40, 41]);

        // A cup with a single club of the save is none of its leagues.
        let towns = ["Bari", "Como", "Genoa", "Lecce", "Parma", "Udine", "Pisa"];
        let mut cup: Vec<(i64, &str)> = (50..).zip(towns).collect();
        cup.push((60, "Roma"));
        let save = [(1, "Nerazzurri", ITA), (2, "Roma", ITA)];
        assert!(guessed(&save, &cup, &[]).is_empty());
        assert_eq!(guessed(&save, &cup[5..], &[]), [55, 56]);
    }

    #[test]
    fn a_word_leads_to_other_clubs_unless_too_many_have_it() {
        let found = |count: i64| {
            let names = (0..count).map(|id| (id, format!("Springfield{id} United")));
            let clubs = NamedClubs::new(names.collect());
            clubs.search(&club_key("Muangthong United")).len()
        };
        assert_eq!((found(20), found(21)), (20, 0));
    }

    /// The save has one club more of a league in which hardly any others are
    /// from the save, and the list lacks it.
    #[test]
    fn a_club_fotmobs_list_lacks_is_known_from_league_tables() {
        const JOR: &[&str] = &["JOR"];
        let save = [(1, "Al Wehdat", JOR), (2, "Al Hussein", JOR)];
        let league = [
            (11, "Wehdat Amman"),
            (12, "Al Hussein"),
            (13, "Ramtha"),
            (14, "Aqaba"),
        ];
        let expected = [(1, 11), (2, 12)];
        assert_eq!(bound_by_name(&save, &league, &[]), expected);
        assert_eq!(guessed(&save, &league, &[]), [11]);
    }

    #[test]
    fn a_club_fotmobs_list_lacks_is_known_from_transfers() {
        const KSA: &[&str] = &["KSA"];
        let squad = players(9003, 20);
        let clubs: [SaveClub<'_>; 2] = [
            (9003, "Damac FC", KSA, &squad),
            (9004, "Al Taawoun", KSA, &[]),
        ];
        let mut world = World::new(&clubs, &[entry(101, "Al Taawoun")]);
        let mut pages = FakePages::default();
        pages.add(101, "Al Taawoun", "KSA", &[]);
        pages.page(101).partners = vec![(582_823, "Damac FC".to_owned())];
        pages.add(582_823, "Damac FC", "KSA", &[&squad]);
        world.settle(&mut pages, None);
        assert_eq!(world.bound(), [(9003, 582_823), (9004, 101)]);
    }

    /// Clubs `1..=count` keep the name at FotMob but nobody of their squad;
    /// the page of club 50 calls it `Inter` and shares `shared` of its players.
    fn bound_in_a_save_of_old(count: u32, name: &str, shared: usize) -> Option<i64> {
        const TOWNS: [&str; 6] = ["Bari", "Como", "Genoa", "Lecce", "Parma", "Udine"];
        let old: Vec<_> = (1..=6).map(|club| players(club, 20)).collect();
        let inter = players(50, 20);
        let mut clubs: Vec<SaveClub<'_>> = (1..=6)
            .map(|club| {
                (
                    club,
                    TOWNS[club as usize - 1],
                    ITA,
                    &old[club as usize - 1][..],
                )
            })
            .collect();
        clubs.push((50, "Inter Milan", ITA, &inter));
        let ids = || (1..=6).zip(TOWNS);
        let catalog: Vec<_> = ids().map(|(id, town)| entry(id, town)).collect();
        let mut world = World::new(&clubs, &catalog);
        let mut league: Vec<(i64, &str)> = ids().collect();
        league.push((8636, name));
        let mut pages = FakePages::default();
        for (club, (id, town)) in (1..=6).zip(ids()) {
            let new = players(100 + club, 20);
            let squad = if club <= count {
                &new
            } else {
                &old[club as usize - 1]
            };
            pages.add(id, town, "ITA", &[squad]);
            pages.table(id, "ITA", &league);
        }
        pages.add(8636, name, "ITA", &[&players(150, 20), &inter[..shared]]);
        let settled = world.settle(&mut pages, None);
        // Nothing better turned up for the others, so they keep their pages.
        assert_eq!(world.bound()[..6].len(), 6);
        assert_eq!(settled.corrected, BTreeSet::new());
        world.identity.fotmob_for_pes(50)
    }

    #[test]
    fn players_in_common_matter_unless_the_save_is_an_old_one() {
        assert_eq!(bound_in_a_save_of_old(0, "Inter", 1), Some(8636));
        assert_eq!(bound_in_a_save_of_old(0, "Inter", 0), None);
        assert_eq!(bound_in_a_save_of_old(4, "Inter", 0), None);
        assert_eq!(bound_in_a_save_of_old(5, "Inter", 0), Some(8636));
        // Both have more to their name than the part they share.
        assert_eq!(bound_in_a_save_of_old(5, "Inter Torino", 0), None);
        assert_eq!(bound_in_a_save_of_old(5, "Inter Torino", 1), Some(8636));
        assert_eq!(bound_in_a_save_of_old(5, "Torino", 1), None);
    }

    /// Whether ten clubs whose pages of `country` add `suffix` to the name, and
    /// show nobody of the club, make a save look old.
    fn looks_outdated(suffix: &str, country: &str) -> bool {
        let names = [
            "Ajax", "Bari", "Como", "Dundee", "Everton", "Fulham", "Genoa", "Huesca", "Ipswich",
            "Juventus",
        ];
        let rosters: Vec<_> = (1..=10).map(|club| players(club, 20)).collect();
        let clubs: Vec<SaveClub<'_>> = (1..)
            .zip(names)
            .zip(&rosters)
            .map(|((id, name), roster)| (id, name, ITA, &roster[..]))
            .collect();
        let catalog: Vec<_> = (1..).zip(names).map(|(id, name)| entry(id, name)).collect();
        let mut world = World::new(&clubs, &catalog);
        let mut pages = FakePages::default();
        for (id, name) in (1..).zip(names) {
            let page = format!("{name}{suffix}");
            pages.add(id, &page, country, &[&players(100 + id as u32, 20)]);
        }
        let facts = SaveFacts {
            countries: &world.countries,
            divisions: &world.divisions,
            evidence: &world.evidence,
        };
        let mut search = Search {
            save: &facts,
            clubs: BTreeMap::new(),
            unread: HashSet::new(),
            gone: HashSet::new(),
            is_outdated: false,
        };
        let ids: Vec<i64> = (1..=10).collect();
        search
            .read(&ids, Reading::Bound, &mut pages, &mut world.identity)
            .unwrap();
        search.looks_outdated(&world.identity)
    }

    #[test]
    fn only_clubs_known_for_certain_show_that_a_save_is_old() {
        assert!(looks_outdated("", "ITA"));
        assert!(!looks_outdated(" Rovers", "ITA"));
        assert!(!looks_outdated("", "SMR"));
    }

    #[test]
    fn a_single_club_is_settled_with_a_few_pages() {
        let (reds, blues) = (players(103, 20), players(104, 20));
        let mut world = World::new(
            &[
                (103, "Liverpool FC", ENG, &reds),
                (104, "Everton FC", ENG, &blues),
                (105, "Leeds United", ENG, &[]),
            ],
            &[
                entry(2219, "Liverpool FC"),
                entry(8668, "Everton FC"),
                entry(8463, "Leeds United"),
            ],
        );
        let mut pages = FakePages::default();
        pages.add(2219, "Liverpool FC", "URU", &[]);
        pages.add(8650, "Liverpool", "ENG", &[&reds]);
        pages.add(8668, "Everton", "ENG", &[&blues]);
        pages.add(8463, "Leeds United", "ENG", &[]);
        pages.table(8668, "ENG", &[(8668, "Everton"), (8650, "Liverpool")]);
        let settled = world.settle(&mut pages, Some(&[103]));
        assert_eq!(world.identity.fotmob_for_pes(103), Some(8650));
        assert_eq!(settled.missing, BTreeSet::new());
        assert_eq!(
            pages.reads,
            [
                (Reading::Bound, vec![2219]),
                (Reading::Guess, vec![8463, 8668]),
                (Reading::Guess, vec![8650]),
            ]
        );

        // Once known, the club's own page is enough.
        pages.reads.clear();
        world.settle(&mut pages, Some(&[103]));
        assert_eq!(pages.reads, [(Reading::Bound, vec![8650])]);
    }

    #[test]
    fn lines_name_the_clubs_worth_a_word() {
        let names: BTreeMap<u32, String> = (1..=20).map(|i| (i, format!("Club {i:02}"))).collect();
        let settled = Settled {
            confirmed: 3,
            // Of the missing club 5 the last line tells.
            corrected: BTreeSet::from([2, 5]),
            found: BTreeSet::from([4, 3]),
            missing: (5..=20).collect(),
        };
        let lines = settled.lines(&names);
        assert_eq!(lines.len(), 4);
        assert!(lines[1].ends_with(": Club 02"), "{}", lines[1]);
        assert!(lines[2].ends_with("2 more clubs: Club 03, Club 04"));
        assert!(lines[3].ends_with("Club 16 and 4 more"), "{}", lines[3]);
        assert!(Settled::default().lines(&names).is_empty());
    }
}
