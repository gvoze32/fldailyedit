//! Per-save FotMob ↔ save club identity.
//!
//! Bindings come from two kinds of evidence only:
//!
//! * names: an unambiguous match between the save's clubs and the crawled
//!   FotMob team catalog ([`fl_sources::team_index`]), and
//! * squad overlap: a complete FotMob current squad whose players sit on one
//!   save club's roster. Overlap bindings are cached per save scope and win
//!   over name bindings.
//!
//! A name is a guess: FotMob knows several clubs called Liverpool FC and lists
//! women's teams under the men's names. The clubs' own pages settle it before
//! anything is planned (`pipeline::clubs`): they confirm a binding, take it
//! back ([`ClubIdentityIndex::deny`]) or fill a gap
//! ([`ClubIdentityIndex::adopt`]).
//!
//! Building the index only reads the cache. [`ClubIdentityIndex::save`] is the
//! one place that writes it; callers skip it on dry runs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::PathBuf;

use fl_fs::write_atomic;
use fl_sources::model::{ClubPage, SquadMember, SquadSnapshot};
use fl_sources::team_index::TeamEntry;
use fl_text::{TokenSetIndex, clean_club_name, fold_text, fuzz, is_non_club_key};
use serde_json::{Map, Value};

use crate::club_names::{
    SharedPart, club_key, is_filler, may_be_same_word, same_team, same_word, team_markers,
    telling_words,
};
use crate::matcher::{MATCH_THRESHOLD_TEAM, NameMatcher, PlayerQuery};

/// Name-pass fuzzy candidates must reach `MATCH_THRESHOLD - FUZZY_MARGIN`.
const MATCH_THRESHOLD: f64 = 90.0;
const FUZZY_MARGIN: f64 = 5.0;
/// `resolve_name` trusts a club-name match only from this confidence.
const CONFIDENT_NAME_SCORE: f64 = 98.0;
const OVERLAP_MIN_SHARE: f64 = 0.75;
const OVERLAP_MIN_MEMBERS: usize = 11;
const OVERLAP_RUNNER_UP_FACTOR: usize = 3;
const OVERLAP_PLAYER_CONFIDENCE: f64 = 90.0;
/// FotMob's long-lived senior identities use ids below this; later
/// women/youth/duplicate sitemap identities use much larger ones.
const LEGACY_FOTMOB_ID_LIMIT: i64 = 200_000;

/// Where one save scope's learned bindings are stored.
#[derive(Debug, Clone)]
pub struct IdentityCache {
    /// `club_identity_cache.json` under the state directory.
    pub path: PathBuf,
    /// Identifies the save the bindings belong to.
    pub save_scope: String,
}

impl IdentityCache {
    pub fn new(path: PathBuf, save_scope: String) -> Self {
        Self { path, save_scope }
    }
}

/// How a binding was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    UnambiguousName,
    SquadOverlap,
}

impl IdentitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnambiguousName => "unambiguous_name",
            Self::SquadOverlap => "squad_overlap",
        }
    }
}

/// One FotMob club bound to one save club.
#[derive(Debug, Clone, PartialEq)]
pub struct IdentityEntry {
    pub fotmob_id: i64,
    pub pes_team_id: u32,
    pub name: String,
    pub slug: String,
    pub url: String,
    /// Name similarity (name pass) or overlap share in percent, one decimal.
    pub match_score: f64,
    pub source: IdentitySource,
}

/// Verdict on a club name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameResolution {
    /// Might be a save club, but not provably one.
    Unresolved,
    /// Confidently not a save club (free agent, unknown outside club).
    Outside,
    Team(u32),
}

/// More of FotMob's clubs than this are called `United`, `City` or `Real`.
pub const MAX_CLUBS_OF_TELLING_WORD: usize = 20;

/// The save club a live squad proves to be, and its share of the squad's
/// recognized players in percent. `hits` comes from [`RosterEvidence::hits`].
pub fn overlap_proof(hits: &[(u32, usize)]) -> Option<(u32, f64)> {
    let recognized: usize = hits.iter().map(|(_, count)| count).sum();
    let &(team, count) = hits.first()?;
    let runner_up = hits.get(1).map_or(0, |hit| hit.1);
    (count >= OVERLAP_MIN_MEMBERS
        && count as f64 >= OVERLAP_MIN_SHARE * recognized as f64
        && count >= OVERLAP_RUNNER_UP_FACTOR * runner_up)
        .then(|| (team, 100.0 * count as f64 / recognized as f64))
}

/// Save roster evidence for squad-overlap learning, prepared once per save.
pub struct RosterEvidence {
    /// Player → save clubs rostering them.
    owners: HashMap<u32, Vec<u32>>,
    matcher: NameMatcher,
}

impl RosterEvidence {
    /// How many players sit on the roster of `team` and of no other club.
    pub fn roster_size(&self, team: u32) -> usize {
        self.owners
            .values()
            .filter(|teams| teams.as_slice() == [team])
            .count()
    }

    /// How many of a live squad's `members` each save club has on its roster,
    /// most first (ties by id). Players of several save clubs prove nothing
    /// and do not count.
    pub fn hits(&self, members: &[SquadMember]) -> Vec<(u32, usize)> {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        let mut seen = HashSet::new();
        for member in members {
            let found = self.matcher.match_player(
                &member.player_name,
                &PlayerQuery {
                    threshold: OVERLAP_PLAYER_CONFIDENCE,
                    nationality: &member.nationality,
                    age: member.age,
                    ..PlayerQuery::default()
                },
            );
            let Some(player_id) = found.id else { continue };
            if found.confidence < OVERLAP_PLAYER_CONFIDENCE || !seen.insert(player_id) {
                continue;
            }
            if let Some([team]) = self.owners.get(&player_id).map(Vec::as_slice) {
                *counts.entry(*team).or_default() += 1;
            }
        }
        let mut ranked: Vec<(u32, usize)> = counts.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked
    }
}

pub struct ClubIdentityIndex {
    pes_clubs: BTreeMap<u32, String>,
    catalog: HashMap<i64, TeamEntry>,
    cache: IdentityCache,
    by_pes: HashMap<u32, IdentityEntry>,
    by_fotmob: HashMap<i64, u32>,
    learned: BTreeMap<i64, u32>,
    provider_names: HashMap<i64, BTreeSet<String>>,
    /// `(FotMob club, save club)` pairs known to be two different clubs.
    denied: HashSet<(i64, u32)>,
    alias_ids: HashMap<String, BTreeSet<u32>>,
    /// By [`club_key`].
    ids_by_key: HashMap<String, BTreeSet<u32>>,
    /// Folded names that are one save club's own name and what FotMob calls
    /// another one (`Athletic Club`).
    contested: HashSet<String>,
    matcher: NameMatcher,
    /// Save clubs whose FotMob club is a guess that nothing has borne out.
    doubted: HashSet<u32>,
    /// The save clubs no FotMob club is known for but by such a guess, with
    /// their [`club_key`]s.
    unsure: Vec<(u32, String)>,
    /// Every name of each save club as a [`club_key`].
    own_keys: HashMap<u32, Vec<String>>,
    pes_folds: HashMap<String, BTreeSet<u32>>,
    /// Every FotMob club by [`club_key`].
    catalog_keys: HashMap<String, Vec<i64>>,
    /// Words too many of those have to tell one from another.
    common_words: HashSet<String>,
    /// What [`resolve_name`](Self::resolve_name) found, until a binding or a
    /// name changes: an update asks for the same few thousand names over and
    /// over, and each takes a comparison with every save club.
    resolved: RefCell<HashMap<String, NameResolution>>,
}

fn club_matcher<'a>(clubs: impl Iterator<Item = (&'a u32, &'a String)>) -> NameMatcher {
    NameMatcher::new(
        std::iter::empty(),
        HashMap::new(),
        clubs.map(|(id, name)| (name.clone(), *id)),
    )
}

/// Rounds to one decimal on the exact binary value, ties to even.
fn round1(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

impl ClubIdentityIndex {
    /// Name pass first, then cached overlap bindings on top. Never writes.
    pub fn build(
        pes_clubs: &BTreeMap<u32, String>,
        catalog: &[TeamEntry],
        cache: IdentityCache,
    ) -> Self {
        let mut index = Self::empty(pes_clubs, catalog, cache);
        for entry in name_bindings(pes_clubs, catalog) {
            index.bind(entry);
        }
        for (fotmob_id, pes_team_id) in load_cache(&index.cache) {
            if !index.pes_clubs.contains_key(&pes_team_id) {
                tracing::warn!(
                    "Dropping cached club binding FotMob {fotmob_id} -> PES {pes_team_id}: club not in save"
                );
                continue;
            }
            let entry = index.overlap_entry(fotmob_id, pes_team_id, "", "", 100.0);
            index.bind(entry);
            index.learned.insert(fotmob_id, pes_team_id);
        }
        index.rebuild_aliases();
        tracing::info!(
            "Club identity index: {}/{} save clubs bound ({} learned from squad overlap)",
            index.by_pes.len(),
            index.pes_clubs.len(),
            index.learned.len()
        );
        index
    }

    fn empty(
        pes_clubs: &BTreeMap<u32, String>,
        catalog: &[TeamEntry],
        cache: IdentityCache,
    ) -> Self {
        let mut pes_folds: HashMap<String, BTreeSet<u32>> = HashMap::new();
        for (id, name) in pes_clubs {
            pes_folds.entry(fold_text(name)).or_default().insert(*id);
        }
        let mut catalog_keys: HashMap<String, Vec<i64>> = HashMap::new();
        for team in catalog {
            let ids = catalog_keys.entry(club_key(&team.name)).or_default();
            ids.push(team.fotmob_id);
        }
        let mut clubs_with: HashMap<&str, usize> = HashMap::new();
        for key in catalog_keys.keys() {
            for word in key.split_whitespace().collect::<HashSet<_>>() {
                *clubs_with.entry(word).or_default() += 1;
            }
        }
        let common_words = clubs_with
            .into_iter()
            .filter(|&(_, count)| count > MAX_CLUBS_OF_TELLING_WORD)
            .map(|(word, _)| word.to_owned())
            .collect();
        Self {
            pes_clubs: pes_clubs.clone(),
            catalog: catalog.iter().map(|t| (t.fotmob_id, t.clone())).collect(),
            cache,
            by_pes: HashMap::new(),
            by_fotmob: HashMap::new(),
            learned: BTreeMap::new(),
            provider_names: HashMap::new(),
            denied: HashSet::new(),
            alias_ids: HashMap::new(),
            ids_by_key: HashMap::new(),
            contested: HashSet::new(),
            matcher: club_matcher(pes_clubs.iter()),
            doubted: HashSet::new(),
            unsure: Vec::new(),
            own_keys: HashMap::new(),
            pes_folds,
            catalog_keys,
            common_words,
            resolved: RefCell::default(),
        }
    }

    // ── binding ───────────────────────────────────────────────────────────

    fn bind(&mut self, entry: IdentityEntry) {
        self.resolved.get_mut().clear();
        if let Some(previous_pes) = self.by_fotmob.remove(&entry.fotmob_id) {
            self.by_pes.remove(&previous_pes);
        }
        if let Some(previous) = self.by_pes.remove(&entry.pes_team_id) {
            self.by_fotmob.remove(&previous.fotmob_id);
            self.learned.remove(&previous.fotmob_id);
        }
        self.doubted.remove(&entry.pes_team_id);
        self.by_fotmob.insert(entry.fotmob_id, entry.pes_team_id);
        self.by_pes.insert(entry.pes_team_id, entry);
    }

    /// The FotMob club of this save club is but a guess: another one may turn
    /// out to be it. Call [`rebuild_aliases`](Self::rebuild_aliases) afterwards.
    pub fn doubt(&mut self, pes_team_id: u32) {
        self.doubted.insert(pes_team_id);
    }

    fn overlap_entry(
        &self,
        fotmob_id: i64,
        pes_team_id: u32,
        name: &str,
        url: &str,
        score: f64,
    ) -> IdentityEntry {
        let (entry_name, slug, entry_url) = match self.catalog.get(&fotmob_id) {
            Some(team) => (team.name.clone(), team.slug.clone(), team.url.clone()),
            None => (
                if name.is_empty() {
                    self.pes_clubs[&pes_team_id].clone()
                } else {
                    name.to_owned()
                },
                String::new(),
                if url.is_empty() {
                    format!("https://www.fotmob.com/teams/{fotmob_id}/overview")
                } else {
                    url.to_owned()
                },
            ),
        };
        IdentityEntry {
            fotmob_id,
            pes_team_id,
            name: entry_name,
            slug,
            url: entry_url,
            match_score: round1(score),
            source: IdentitySource::SquadOverlap,
        }
    }

    fn apply_learned(&mut self, fotmob_id: i64, pes_team_id: u32, entry: IdentityEntry) {
        let current = self.by_fotmob.get(&fotmob_id).copied();
        let holder = self.by_pes.get(&pes_team_id).map(|e| e.fotmob_id);
        if current.is_some_and(|c| c != pes_team_id) || holder.is_some_and(|h| h != fotmob_id) {
            tracing::warn!(
                "Squad overlap rebinds FotMob {fotmob_id} to PES {pes_team_id} (was FotMob->PES {current:?}, PES held FotMob {holder:?})"
            );
        }
        self.bind(entry);
        self.learned.insert(fotmob_id, pes_team_id);
    }

    /// FotMob club `fotmob_id` is not save club `pes_team_id`, whatever their
    /// names say: drop the binding and do not accept the name again.
    pub fn deny(&mut self, fotmob_id: i64, pes_team_id: u32) {
        self.denied.insert((fotmob_id, pes_team_id));
        if self.by_fotmob.get(&fotmob_id) == Some(&pes_team_id) {
            self.by_fotmob.remove(&fotmob_id);
            self.by_pes.remove(&pes_team_id);
            self.learned.remove(&fotmob_id);
        }
    }

    /// Whether the two are known to be different clubs.
    pub fn is_denied(&self, fotmob_id: i64, pes_team_id: u32) -> bool {
        self.denied.contains(&(fotmob_id, pes_team_id))
    }

    /// Bind the club of `page` to a save club that has no binding.
    /// `squad_share` is set when its live squad shows it (in percent); such a
    /// binding is remembered for later runs.
    pub fn adopt(&mut self, page: &ClubPage, pes_team_id: u32, squad_share: Option<f64>) {
        let fotmob_id = page.team_id_fotmob;
        self.denied.remove(&(fotmob_id, pes_team_id));
        let mut entry = self.overlap_entry(
            fotmob_id,
            pes_team_id,
            &page.name,
            "",
            squad_share.unwrap_or(100.0),
        );
        if squad_share.is_some() {
            self.learned.insert(fotmob_id, pes_team_id);
        } else {
            entry.source = IdentitySource::UnambiguousName;
        }
        self.bind(entry);
    }

    /// Remember the names a club's own page uses for it.
    pub fn note_names(&mut self, page: &ClubPage) {
        self.resolved.get_mut().clear();
        let names = self.provider_names.entry(page.team_id_fotmob).or_default();
        for name in [&page.name, &page.short_name] {
            if !name.is_empty() {
                names.insert(name.clone());
            }
        }
    }

    /// Names an entry is known by: catalog name, slug words, provider names.
    fn entry_names(&self, entry: &IdentityEntry) -> BTreeSet<String> {
        let mut names = BTreeSet::from([entry.name.clone()]);
        if !entry.slug.is_empty() {
            names.insert(entry.slug.replace('-', " "));
        }
        if let Some(provider) = self.provider_names.get(&entry.fotmob_id) {
            names.extend(provider.iter().cloned());
        }
        names
    }

    /// Bring the names of [`resolve_name`](Self::resolve_name) and
    /// [`aliases`](Self::aliases) in line with the bindings, after changing any.
    pub fn rebuild_aliases(&mut self) {
        self.resolved.get_mut().clear();
        let mut alias_ids: HashMap<String, BTreeSet<u32>> = HashMap::new();
        let mut ids_by_key: HashMap<String, BTreeSet<u32>> = HashMap::new();
        let mut contested = HashSet::new();
        // A save club is what its own name says as well: "Barcelona" may be
        // FC Barcelona even while only Barcelona SC has a FotMob club.
        for (&pes_team_id, name) in &self.pes_clubs {
            ids_by_key
                .entry(club_key(name))
                .or_default()
                .insert(pes_team_id);
        }
        for (&pes_team_id, entry) in &self.by_pes {
            for alias in self.entry_names(entry) {
                ids_by_key
                    .entry(club_key(&alias))
                    .or_default()
                    .insert(pes_team_id);
                let folded = fold_text(&alias);
                if folded.is_empty() {
                    continue;
                }
                if self.is_only_pes_fold(&folded, pes_team_id) {
                    alias_ids.entry(folded).or_default().insert(pes_team_id);
                } else {
                    contested.insert(folded);
                }
            }
        }
        // Nothing but a prefix, or in another script.
        ids_by_key.remove("");
        self.alias_ids = alias_ids;
        self.ids_by_key = ids_by_key;
        self.contested = contested;
        self.unsure = self
            .pes_clubs
            .iter()
            .filter(|(id, _)| !self.by_pes.contains_key(id) || self.doubted.contains(id))
            .map(|(&id, name)| (id, club_key(name)))
            .collect();
        self.own_keys = self
            .pes_clubs
            .keys()
            .map(|&id| (id, self.keys_of(id)))
            .collect();
    }

    /// No other save club is literally named `folded`.
    fn is_only_pes_fold(&self, folded: &str, pes_team_id: u32) -> bool {
        self.pes_folds
            .get(folded)
            .is_none_or(|ids| ids.len() == 1 && ids.contains(&pes_team_id))
    }

    // ── lookups ───────────────────────────────────────────────────────────

    pub fn pes_for_fotmob(&self, fotmob_id: i64) -> Option<u32> {
        self.by_fotmob.get(&fotmob_id).copied()
    }

    pub fn fotmob_for_pes(&self, pes_team_id: u32) -> Option<i64> {
        self.by_pes.get(&pes_team_id).map(|e| e.fotmob_id)
    }

    /// Every save club with its name.
    pub fn save_clubs(&self) -> &BTreeMap<u32, String> {
        &self.pes_clubs
    }

    /// FotMob's list of clubs.
    pub fn catalog(&self) -> impl Iterator<Item = &TeamEntry> {
        self.catalog.values()
    }

    /// The save club literally called `name`.
    pub fn save_club_named(&self, name: &str) -> Option<u32> {
        let ids = self.pes_folds.get(&fold_text(fl_text::strip(name)))?;
        (ids.len() == 1).then(|| ids.first().copied()).flatten()
    }

    /// Whether `name`, which resembles the save club's, can be nothing but
    /// that club: it means the same team of it (not `Columbus Crew 2`), has no
    /// word the club's own names lack (`Western Sydney Wanderers` is not
    /// Sydney FC), and FotMob knows no other club by it (`York City` is not New
    /// York City).
    fn can_only_be(&self, name: &str, pes_team_id: u32) -> bool {
        let key = club_key(name);
        let entry = self.by_pes.get(&pes_team_id);
        let own = &self.own_keys[&pes_team_id];
        let known_word = |word: &str| {
            is_filler(word)
                || word.chars().all(|c| c.is_ascii_digit())
                || own
                    .iter()
                    .flat_map(|name| name.split_whitespace())
                    .any(|own| same_word(word, own))
        };
        // A youth or women's side listed as plain "PSV" does not make PSV
        // Eindhoven unsure, a club as old as the save's does (York City).
        let newcomer = |id: i64| id >= LEGACY_FOTMOB_ID_LIMIT;
        same_team(name, &self.pes_clubs[&pes_team_id])
            && key.split_whitespace().all(known_word)
            && match (entry, self.catalog_keys.get(&key)) {
                (Some(entry), Some(ids)) => {
                    ids.contains(&entry.fotmob_id)
                        || (!newcomer(entry.fotmob_id) && ids.iter().all(|&id| newcomer(id)))
                }
                _ => true,
            }
    }

    /// Verdict on a club name: a save club, provably outside the save, or unsure.
    pub fn resolve_name(&self, name: &str) -> NameResolution {
        if let Some(&known) = self.resolved.borrow().get(name) {
            return known;
        }
        let verdict = self.judge_name(name);
        self.resolved.borrow_mut().insert(name.to_owned(), verdict);
        verdict
    }

    fn judge_name(&self, name: &str) -> NameResolution {
        let clean = fl_text::strip(name);
        let folded = fold_text(clean);
        if is_non_club_key(&folded) {
            return NameResolution::Outside;
        }
        if self.contested.contains(&folded) {
            return NameResolution::Unresolved;
        }
        // A name in full says more than one that needs its "FC" left out.
        let hits = self
            .alias_ids
            .get(&folded)
            .or_else(|| self.pes_folds.get(&folded))
            .or_else(|| self.ids_by_key.get(&club_key(clean)));
        if let Some(hits) = hits {
            return match (hits.len(), hits.first()) {
                (1, Some(&id)) => NameResolution::Team(id),
                _ => NameResolution::Unresolved,
            };
        }
        let found = self.matcher.match_team(clean, None);
        match found.id {
            Some(id) if found.confidence >= CONFIDENT_NAME_SCORE && self.can_only_be(clean, id) => {
                NameResolution::Team(id)
            }
            None if found.confidence < MATCH_THRESHOLD_TEAM => NameResolution::Outside,
            _ if self.is_another_club(clean) => NameResolution::Outside,
            _ => NameResolution::Unresolved,
        }
    }

    /// Whether two [`club_key`]s may be one club's: they read alike, or share a
    /// word that tells clubs apart.
    pub fn may_be_one_club(&self, a: &str, b: &str) -> bool {
        let mut words = telling_words(a).filter(|&word| !self.common_words.contains(word));
        fuzz::ratio(a, b) >= MATCH_THRESHOLD_TEAM
            || words.any(|word| {
                b.split_whitespace()
                    .any(|other| may_be_same_word(word, other))
            })
    }

    /// Whether a FotMob club that is none of the save's clubs is outside the
    /// save, though its `name` resembles some of them. It may still be a save
    /// club no FotMob club is known for, or the second team of one.
    pub fn is_outside(&self, fotmob_id: i64, name: &str) -> bool {
        let key = club_key(name);
        !self.by_fotmob.contains_key(&fotmob_id)
            && team_markers(name).is_empty()
            && self.unsure.iter().all(|(team, own)| {
                self.is_denied(fotmob_id, *team) || !self.may_be_one_club(&key, own)
            })
    }

    /// Whether a source may mean the save club by `name`, which it may know by
    /// FotMob id too.
    pub fn may_be(&self, name: &str, fotmob_id: Option<i64>, pes_team_id: u32) -> bool {
        let is_another = |id: i64| {
            let own = self.fotmob_for_pes(pes_team_id);
            self.is_denied(id, pes_team_id)
                || own.is_some_and(|own| own != id && !self.doubted.contains(&pes_team_id))
        };
        let key = club_key(name);
        !fotmob_id.is_some_and(is_another)
            && same_team(name, &self.pes_clubs[&pes_team_id])
            && self.own_keys[&pes_team_id]
                .iter()
                .any(|own| self.may_be_one_club(&key, own))
    }

    /// Whether too many clubs have this word in their names to tell one from
    /// another.
    pub fn is_common_word(&self, word: &str) -> bool {
        self.common_words.contains(word)
    }

    /// Whether `name` is that of a club outside the save, though it resembles
    /// a save club's: FotMob knows clubs of exactly this name, all outside the
    /// save, and no save club's names have all its words (`Newcastle Jets`).
    fn is_another_club(&self, name: &str) -> bool {
        let key = club_key(name);
        let has_every_word = |names: &[String]| {
            key.split_whitespace().all(|word| {
                is_filler(word)
                    || names
                        .iter()
                        .flat_map(|name| name.split_whitespace())
                        .any(|own| same_word(word, own))
            })
        };
        self.catalog_keys
            .get(&key)
            .is_some_and(|ids| ids.iter().all(|&id| self.is_outside(id, name)))
            && !self
                .pes_clubs
                .keys()
                .any(|team| has_every_word(&self.own_keys[team]))
    }

    /// What the two [`club_key`]s have in common, unless many a club has that.
    pub fn telling_part(&self, a: &str, b: &str) -> Option<SharedPart> {
        let is_common = |word: &String| self.common_words.contains(word);
        SharedPart::of(a, b).filter(|part| part.is_whole_name || !part.words.iter().all(is_common))
    }

    /// Every name of a save club as a [`club_key`].
    pub fn keys_of(&self, pes_team_id: u32) -> Vec<String> {
        self.by_pes
            .get(&pes_team_id)
            .map(|entry| self.entry_names(entry))
            .into_iter()
            .flatten()
            .chain([self.pes_clubs[&pes_team_id].clone()])
            .map(|name| club_key(&name))
            .collect()
    }

    /// Bindings sorted by FotMob id.
    pub fn entries(&self) -> Vec<IdentityEntry> {
        let mut entries: Vec<IdentityEntry> = self.by_pes.values().cloned().collect();
        entries.sort_by_key(|e| e.fotmob_id);
        entries
    }

    /// Each bound club's name in its FotMob page address, by FotMob id.
    pub fn slugs(&self) -> HashMap<i64, String> {
        self.by_pes
            .values()
            .map(|entry| (entry.fotmob_id, entry.slug.clone()))
            .collect()
    }

    /// Bindings learned from squad overlap (FotMob id → save club), the part that is cached.
    pub fn learned(&self) -> &BTreeMap<i64, u32> {
        &self.learned
    }

    /// Provider-name aliases → save club name, sorted by alias, for
    /// [`NameMatcher::set_team_aliases`].
    pub fn aliases(&self) -> Vec<(String, String)> {
        let mut aliases = BTreeMap::new();
        for (&pes_team_id, entry) in &self.by_pes {
            let mut names = BTreeSet::from([entry.name.clone()]);
            if let Some(provider) = self.provider_names.get(&entry.fotmob_id) {
                names.extend(provider.iter().cloned());
            }
            for alias in names {
                let folded = fold_text(&alias);
                let owned_alone = self
                    .alias_ids
                    .get(&folded)
                    .is_some_and(|ids| ids.len() == 1 && ids.contains(&pes_team_id));
                if !folded.is_empty() && owned_alone {
                    aliases.insert(alias, self.pes_clubs[&pes_team_id].clone());
                }
            }
        }
        aliases.into_iter().collect()
    }

    // ── learning ──────────────────────────────────────────────────────────

    /// Index the save's rosters: who owns each player, and a player matcher over
    /// rostered players. Only rosters of this index's clubs count.
    pub fn prepare_rosters(
        &self,
        rosters: &HashMap<u32, Vec<u32>>,
        player_names: &HashMap<u32, String>,
    ) -> RosterEvidence {
        let mut owners: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&team_id, players) in rosters {
            if !self.pes_clubs.contains_key(&team_id) {
                continue;
            }
            for &player in players {
                let teams = owners.entry(player).or_default();
                if !teams.contains(&team_id) {
                    teams.push(team_id);
                }
            }
        }
        let mut rostered: Vec<u32> = owners.keys().copied().collect();
        rostered.sort_unstable();
        let records: Vec<(String, u32)> = rostered
            .into_iter()
            .filter_map(|id| {
                let name = player_names.get(&id).filter(|n| !n.is_empty())?;
                Some((name.clone(), id))
            })
            .collect();
        RosterEvidence {
            owners,
            matcher: NameMatcher::new(records, HashMap::new(), std::iter::empty()),
        }
    }

    /// Bind a FotMob club to the one save club its current squad overlaps.
    pub fn learn_from_snapshot(
        &mut self,
        snapshot: &SquadSnapshot,
        evidence: &RosterEvidence,
    ) -> Option<u32> {
        if snapshot.members.len() < OVERLAP_MIN_MEMBERS {
            return None;
        }
        if snapshot.team_id_fotmob > 0 && !snapshot.club_name.is_empty() {
            self.resolved.get_mut().clear();
            self.provider_names
                .entry(snapshot.team_id_fotmob)
                .or_default()
                .insert(snapshot.club_name.clone());
        }
        let learned = self.learn(snapshot, &evidence.hits(&snapshot.members));
        if learned.is_some() {
            self.rebuild_aliases();
        }
        learned
    }

    /// [`learn_from_snapshot`](Self::learn_from_snapshot) for `hits` already
    /// counted. Call [`rebuild_aliases`](Self::rebuild_aliases) afterwards.
    pub fn learn(&mut self, snapshot: &SquadSnapshot, hits: &[(u32, usize)]) -> Option<u32> {
        let fotmob_id = snapshot.team_id_fotmob;
        if fotmob_id <= 0 || snapshot.members.len() < OVERLAP_MIN_MEMBERS {
            return None;
        }
        let proven = overlap_proof(hits).filter(|(team, _)| {
            same_team(&self.pes_clubs[team], &snapshot.club_name)
                && !self.is_denied(fotmob_id, *team)
        });
        let Some((team, share)) = proven else {
            tracing::info!(
                "FotMob club {} ({fotmob_id}) squad overlap inconclusive: {:?}",
                snapshot.club_name,
                &hits[..hits.len().min(2)]
            );
            return None;
        };
        let entry = self.overlap_entry(
            fotmob_id,
            team,
            &snapshot.club_name,
            &snapshot.source_url,
            share,
        );
        self.apply_learned(fotmob_id, team, entry);
        Some(team)
    }

    // ── persistence ───────────────────────────────────────────────────────

    /// Persist this scope's learned bindings (atomic; other scopes are kept).
    ///
    /// The only write the index ever makes: callers skip it on dry runs.
    pub fn save(&self) -> io::Result<()> {
        let mut payload = match std::fs::read_to_string(&self.cache.path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => map,
                Ok(_) => Map::new(),
                Err(error) => {
                    tracing::warn!(
                        "Replacing unreadable club identity cache {}: {error}",
                        self.cache.path.display()
                    );
                    Map::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Map::new(),
            Err(error) => {
                tracing::warn!(
                    "Replacing unreadable club identity cache {}: {error}",
                    self.cache.path.display()
                );
                Map::new()
            }
        };
        let scope: Map<String, Value> = self
            .learned
            .iter()
            .map(|(fotmob_id, pes)| (fotmob_id.to_string(), Value::from(*pes)))
            .collect();
        payload.insert(self.cache.save_scope.clone(), Value::Object(scope));
        let mut text = serde_json::to_string_pretty(&sorted(Value::Object(payload)))
            .map_err(io::Error::other)?;
        text.push('\n');
        write_atomic(&self.cache.path, text.as_bytes())
    }
}

/// Recursively sorts object keys.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let ordered: BTreeMap<String, Value> =
                map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(ordered.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// Learned bindings of the cache's scope, in file order. Unreadable files and
/// malformed entries are ignored.
fn load_cache(cache: &IdentityCache) -> Vec<(i64, u32)> {
    let text = match std::fs::read_to_string(&cache.path) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    "Ignoring unreadable club identity cache {}: {error}",
                    cache.path.display()
                );
            }
            return Vec::new();
        }
    };
    let payload: Value = match serde_json::from_str(&text) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                "Ignoring unreadable club identity cache {}: {error}",
                cache.path.display()
            );
            return Vec::new();
        }
    };
    let Some(Value::Object(scoped)) = payload.get(&cache.save_scope) else {
        return Vec::new();
    };
    let mut learned = Vec::new();
    for (raw_fotmob_id, raw_pes_id) in scoped {
        let parsed = raw_fotmob_id
            .trim()
            .parse::<i64>()
            .ok()
            .zip(match raw_pes_id {
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            });
        match parsed.and_then(|(f, p)| Some((f, u32::try_from(p).ok()?))) {
            Some(pair) => learned.push(pair),
            None => {
                tracing::warn!("Ignoring malformed club identity cache entry {raw_fotmob_id:?}")
            }
        }
    }
    learned
}

// ── name pass ─────────────────────────────────────────────────────────────

/// Substantive token link for fuzzy-only matches: a shared token of 3+
/// characters, or one token being a 4+ character prefix of another.
fn has_meaningful_fuzzy_overlap(pes_name: &str, fotmob_name: &str) -> bool {
    let pes = clean_club_name(pes_name);
    let fotmob = clean_club_name(fotmob_name);
    let pes_tokens: BTreeSet<&str> = pes.split_whitespace().collect();
    let fotmob_tokens: BTreeSet<&str> = fotmob.split_whitespace().collect();
    if pes_tokens
        .intersection(&fotmob_tokens)
        .any(|token| token.chars().count() >= 3)
    {
        return true;
    }
    pes_tokens.iter().any(|&a| {
        fotmob_tokens.iter().any(|&b| {
            let (shorter, longer) = if a.chars().count() <= b.chars().count() {
                (a, b)
            } else {
                (b, a)
            };
            shorter.chars().count() >= 4 && longer.starts_with(shorter)
        })
    })
}

#[derive(Clone, Copy)]
struct Proposal {
    /// 3 = identical folded name, 2 = identical after affix removal, 1 = fuzzy.
    tier: u8,
    score: f64,
    index: usize,
}

/// One-to-one save club → FotMob club mappings that names alone prove.
fn name_bindings(pes_clubs: &BTreeMap<u32, String>, catalog: &[TeamEntry]) -> Vec<IdentityEntry> {
    let folded_names: Vec<String> = catalog.iter().map(|t| fold_text(&t.name)).collect();
    let mut by_fold: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_clean: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, team) in catalog.iter().enumerate() {
        by_fold.entry(&folded_names[index]).or_default().push(index);
        by_clean
            .entry(clean_club_name(&team.name))
            .or_default()
            .push(index);
    }
    let token_set_index = TokenSetIndex::new(folded_names.iter().map(String::as_str));
    let cutoff = MATCH_THRESHOLD - FUZZY_MARGIN;

    let mut proposals: Vec<(u32, f64, usize)> = Vec::new();
    for (&pes_team_id, pes_name) in pes_clubs {
        let norm_pes = fold_text(pes_name);
        let mut tiers: HashMap<usize, (u8, f64)> = HashMap::new();
        for &index in by_fold.get(norm_pes.as_str()).into_iter().flatten() {
            tiers.insert(index, (3, 100.0));
        }
        for &index in by_clean
            .get(&clean_club_name(pes_name))
            .into_iter()
            .flatten()
        {
            tiers.entry(index).or_insert((2, 98.0));
        }
        let mut fuzzy: HashMap<usize, f64> = HashMap::new();
        let mut take = |index: usize, score: f64| {
            let held = fuzzy.entry(index).or_insert(0.0);
            *held = held.max(score);
        };
        for (index, score) in token_set_index.extract(&norm_pes, cutoff) {
            take(index, score);
        }
        for (index, name) in folded_names.iter().enumerate() {
            for score in [
                fuzz::token_sort_ratio_with_cutoff(&norm_pes, name, cutoff),
                fuzz::wratio_with_cutoff(&norm_pes, name, cutoff),
            ] {
                if score >= cutoff {
                    take(index, score);
                }
            }
        }
        for (index, score) in fuzzy {
            tiers.entry(index).or_insert((1, score));
        }

        let mut scored: Vec<Proposal> = tiers
            .into_iter()
            .filter(|&(index, _)| same_team(pes_name, &catalog[index].name))
            .map(|(index, (tier, score))| Proposal { tier, score, index })
            .collect();
        scored.sort_by(|a, b| {
            b.tier
                .cmp(&a.tier)
                .then(b.score.total_cmp(&a.score))
                .then(catalog[a.index].fotmob_id.cmp(&catalog[b.index].fotmob_id))
        });
        let Some(&(mut best)) = scored.first() else {
            continue;
        };
        if best.score < MATCH_THRESHOLD {
            continue;
        }
        let same_tier_runner = scored[1..].iter().find(|c| c.tier == best.tier);
        if same_tier_runner.is_some_and(|runner| best.score - runner.score < FUZZY_MARGIN) {
            let legacy: Vec<Proposal> = scored
                .iter()
                .copied()
                .filter(|c| {
                    c.tier == best.tier
                        && best.score - c.score < FUZZY_MARGIN
                        && catalog[c.index].fotmob_id < LEGACY_FOTMOB_ID_LIMIT
                })
                .collect();
            let [only] = legacy[..] else { continue };
            best = only;
        }
        if best.tier == 1 && !has_meaningful_fuzzy_overlap(pes_name, &catalog[best.index].name) {
            continue;
        }
        proposals.push((pes_team_id, best.score, best.index));
    }

    let mut proposed: HashMap<i64, usize> = HashMap::new();
    for &(_, _, index) in &proposals {
        *proposed.entry(catalog[index].fotmob_id).or_default() += 1;
    }
    proposals
        .into_iter()
        .filter(|&(_, _, index)| proposed[&catalog[index].fotmob_id] == 1)
        .map(|(pes_team_id, score, index)| {
            let team = &catalog[index];
            IdentityEntry {
                fotmob_id: team.fotmob_id,
                pes_team_id,
                name: team.name.clone(),
                slug: team.slug.clone(),
                url: team.url.clone(),
                match_score: round1(score),
                source: IdentitySource::UnambiguousName,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team(id: i64, name: &str) -> TeamEntry {
        TeamEntry {
            fotmob_id: id,
            name: name.to_owned(),
            slug: name.to_lowercase().replace(' ', "-"),
            url: format!("https://www.fotmob.com/teams/{id}/overview/x"),
        }
    }

    const FIRST: [&str; 20] = [
        "Aaron", "Bruno", "Carlos", "Dmitri", "Emil", "Fabio", "Goran", "Hugo", "Ivan", "Jonas",
        "Karim", "Luca", "Mateo", "Nils", "Oscar", "Pavel", "Quentin", "Rafael", "Stefan", "Tomas",
    ];
    const LAST: [&str; 40] = [
        "Abernathy",
        "Brightwell",
        "Castellanos",
        "Dragomir",
        "Eriksen",
        "Fontaine",
        "Gallagher",
        "Hrubesch",
        "Iwobi",
        "Jablonski",
        "Kowalczyk",
        "Lindqvist",
        "Mendieta",
        "Nakamura",
        "Okonkwo",
        "Pellegrini",
        "Quaresma",
        "Rautavaara",
        "Szczesny",
        "Takahashi",
        "Underwood",
        "Valbuena",
        "Whitfield",
        "Xhaka",
        "Yamaguchi",
        "Zubizarreta",
        "Arbeloa",
        "Benzema",
        "Cuadrado",
        "Dembele",
        "Etxeberria",
        "Fernandinho",
        "Gundogan",
        "Hazard",
        "Immobile",
        "Jorginho",
        "Kimmich",
        "Lewandowski",
        "Modric",
        "Neuer",
    ];

    fn players(start: usize, count: usize) -> Vec<(u32, String)> {
        (start..start + count)
            .map(|i| {
                (
                    1000 + i as u32,
                    format!("{} {}", FIRST[i % FIRST.len()], LAST[i]),
                )
            })
            .collect()
    }

    fn snapshot(fotmob_id: i64, club: &str, names: &[String]) -> SquadSnapshot {
        SquadSnapshot {
            club_name: club.to_owned(),
            team_id_fotmob: fotmob_id,
            members: names
                .iter()
                .map(|n| SquadMember {
                    player_name: n.clone(),
                    ..SquadMember::default()
                })
                .collect(),
            source_url: format!("https://www.fotmob.com/teams/{fotmob_id}/squad"),
            complete: true,
            primary_league_id: None,
            formation: None,
            formation_source_url: String::new(),
        }
    }

    fn build(
        dir: &std::path::Path,
        pes: &[(u32, &str)],
        catalog: &[TeamEntry],
        scope: &str,
    ) -> ClubIdentityIndex {
        let clubs = pes.iter().map(|(id, n)| (*id, (*n).to_owned())).collect();
        ClubIdentityIndex::build(
            &clubs,
            catalog,
            IdentityCache::new(dir.join("club_identity_cache.json"), scope.to_owned()),
        )
    }

    fn rosters_of(
        groups: &[(u32, &[(u32, String)])],
    ) -> (HashMap<u32, Vec<u32>>, HashMap<u32, String>) {
        let mut rosters = HashMap::new();
        let mut names = HashMap::new();
        for (team, group) in groups {
            rosters.insert(*team, group.iter().map(|(id, _)| *id).collect());
            names.extend(group.iter().cloned());
        }
        (rosters, names)
    }

    fn only_names(group: &[(u32, String)]) -> Vec<String> {
        group.iter().map(|(_, n)| n.clone()).collect()
    }

    #[test]
    fn name_pass_binds_unambiguous_names_and_rejects_ties() {
        let dir = tempfile::tempdir().unwrap();
        let pes = [
            (2, "Alpha Club"),
            (3, "Beta FC"),
            (4, "Gamma FC"),
            (5, "Racing Santander"),
            (6, "Delta FC"),
        ];
        let catalog = [
            team(20, "Alpha Club"),
            team(30, "Beta FC"),
            team(31, "Beta FC"),
            team(40, "Gamma Women"),
            team(50, "Racing"),
            team(51, "Racing Santander"),
            team(60, "Delta FC"),
            team(600_000, "Delta FC"),
        ];
        let index = build(dir.path(), &pes, &catalog, "save-a");
        let by_pes: HashMap<u32, IdentityEntry> = index
            .entries()
            .into_iter()
            .map(|e| (e.pes_team_id, e))
            .collect();
        assert_eq!(by_pes[&2].fotmob_id, 20);
        assert_eq!(by_pes[&2].source, IdentitySource::UnambiguousName);
        assert!(!by_pes.contains_key(&3));
        assert!(!by_pes.contains_key(&4));
        assert_eq!(by_pes[&5].fotmob_id, 51);
        assert_eq!(by_pes[&6].fotmob_id, 60);
        assert_eq!(index.pes_for_fotmob(51), Some(5));
        assert_eq!(index.fotmob_for_pes(6), Some(60));
        assert_eq!(index.pes_for_fotmob(31), None);
    }

    #[test]
    fn fuzzy_index_rejects_short_unrelated_club_name() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[(200, "Ceres Negros")],
            &[team(2313, "Os")],
            "s",
        );
        assert!(index.entries().is_empty());
    }

    #[test]
    fn pes_reserve_team_does_not_claim_senior_fotmob_club() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[(100, "Real Sociedad"), (101, "Real Sociedad B")],
            &[team(8560, "Real Sociedad")],
            "s",
        );
        assert_eq!(index.pes_for_fotmob(8560), Some(100));
        assert_eq!(index.fotmob_for_pes(101), None);
    }

    #[test]
    fn squad_overlap_binds_renamed_club() {
        let dir = tempfile::tempdir().unwrap();
        let bayern = players(0, 20);
        let other = players(20, 20);
        let (rosters, names) = rosters_of(&[(1, &bayern), (2, &other)]);
        let mut index = build(
            dir.path(),
            &[(1, "FC Bayern München"), (2, "Olympique Lyonnais")],
            &[team(9823, "Bayern Munich")],
            "s",
        );
        let mut squad = only_names(&bayern[..18]);
        squad.extend(only_names(&other[..2]));
        squad.push("Unknown Youngster".to_owned());
        let evidence = index.prepare_rosters(&rosters, &names);

        assert_eq!(
            index.learn_from_snapshot(&snapshot(9823, "Bayern Munich", &squad), &evidence),
            Some(1)
        );

        assert_eq!(index.pes_for_fotmob(9823), Some(1));
        let entry = index
            .entries()
            .into_iter()
            .find(|e| e.fotmob_id == 9823)
            .unwrap();
        assert_eq!(entry.source, IdentitySource::SquadOverlap);
        assert_eq!(index.resolve_name("Bayern Munich"), NameResolution::Team(1));
        assert!(
            index
                .aliases()
                .contains(&("Bayern Munich".to_owned(), "FC Bayern München".to_owned()))
        );
    }

    #[test]
    fn ambiguous_and_small_overlaps_are_not_bound() {
        let dir = tempfile::tempdir().unwrap();
        let first = players(0, 20);
        let second = players(20, 20);
        let (rosters, names) = rosters_of(&[(1, &first), (2, &second)]);
        let mut index = build(dir.path(), &[(1, "Alpha Club"), (2, "Beta Club")], &[], "s");
        let evidence = index.prepare_rosters(&rosters, &names);

        let mut squad = only_names(&first[..12]);
        squad.extend(only_names(&second[..12]));
        assert_eq!(
            index.learn_from_snapshot(&snapshot(777, "Gamma United", &squad), &evidence),
            None
        );
        assert_eq!(index.pes_for_fotmob(777), None);
        assert!(index.entries().is_empty());

        let mut small = only_names(&first[..5]);
        small.extend("ABCDEFGHIJ".chars().map(|c| format!("Stranger {c}")));
        assert_eq!(
            index.learn_from_snapshot(&snapshot(5, "Alpha", &small), &evidence),
            None
        );
    }

    #[test]
    fn overlap_evidence_overrides_name_binding() {
        let dir = tempfile::tempdir().unwrap();
        let squad = players(0, 20);
        let (rosters, names) = rosters_of(&[(4219, &squad)]);
        let mut index = build(
            dir.path(),
            &[(4219, "Como 1907")],
            &[team(10171, "Como"), team(1_802_179, "Calcio Como 1907")],
            "s",
        );
        assert_eq!(index.pes_for_fotmob(1_802_179), Some(4219));
        let evidence = index.prepare_rosters(&rosters, &names);

        let learned =
            index.learn_from_snapshot(&snapshot(10171, "Como", &only_names(&squad)), &evidence);

        assert_eq!(learned, Some(4219));
        assert_eq!(index.pes_for_fotmob(10171), Some(4219));
        assert_eq!(index.pes_for_fotmob(1_802_179), None);
        assert_eq!(index.fotmob_for_pes(4219), Some(10171));
    }

    #[test]
    fn resolve_name_never_treats_weak_match_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[(1, "FC Bayern München"), (2, "Manchester United")],
            &[],
            "s",
        );
        assert_eq!(
            index.resolve_name("FC Bayern München"),
            NameResolution::Team(1)
        );
        assert_eq!(
            index.resolve_name("Bayern München"),
            NameResolution::Team(1)
        );
        assert_eq!(
            index.resolve_name("Manchester Utd"),
            NameResolution::Unresolved
        );
        assert_eq!(index.resolve_name("Free agent"), NameResolution::Outside);
        assert_eq!(
            index.resolve_name("Kawasaki Frontale"),
            NameResolution::Outside
        );
    }

    /// One word in common is not a name in common.
    #[test]
    fn resolve_name_does_not_confuse_clubs_that_share_words() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[
                (1, "New York City FC"),
                (2, "Sydney FC"),
                (3, "Port FC"),
                (4, "Real Madrid"),
                (5, "Inter Miami CF"),
                (6, "PSV Eindhoven"),
            ],
            &[
                team(546_238, "New York City Fc"),
                team(8633, "Real Madrid"),
                team(960_720, "Inter Miami Cf"),
                team(8640, "Psv Eindhoven"),
                team(9832, "York City"),
                team(582_000, "Miami Fc"),
                team(856_501, "Psv"),
            ],
            "s",
        );
        for other in [
            "York City",
            "Western Sydney Wanderers",
            "Port Vale",
            "Real Madrid Castilla",
            "Miami FC",
        ] {
            assert_eq!(
                index.resolve_name(other),
                NameResolution::Unresolved,
                "{other}"
            );
        }
        // A newer entry named after the club itself is no other club.
        assert_eq!(index.resolve_name("PSV"), NameResolution::Team(6));
        assert_eq!(index.resolve_name("New York City"), NameResolution::Team(1));

        // Santiago's club is not the Spanish one, whether or not FotMob lists it.
        let argentine = team(213_596, "Central Cordoba De Santiago");
        for others in [&[argentine][..], &[]] {
            let mut catalog = vec![team(7878, "Cordoba")];
            catalog.extend_from_slice(others);
            let dir = tempfile::tempdir().unwrap();
            let index = build(dir.path(), &[(1765, "Córdoba CF")], &catalog, "s");
            let central = index.resolve_name("Central Córdoba de Santiago");
            assert!(!matches!(central, NameResolution::Team(_)), "{central:?}");
            assert_eq!(index.resolve_name("Córdoba"), NameResolution::Team(1765));
        }
    }

    /// Neither dots and hyphens nor the name of its city abroad make another
    /// club.
    #[test]
    fn a_club_is_known_however_its_name_is_written() {
        let clubs = [
            (1, "Al Hilal SFC", team(8015, "Al Hilal")),
            (2, "Legia Warszawa", team(8673, "Legia Warszawa")),
            (3, "RB Salzburg", team(10013, "Salzburg")),
            (4, "Deportivo La Coruña", team(9783, "Deportivo La Coruna")),
            (5, "Kilmarnock FC", team(8597, "Kilmarnock")),
            (6, "Slavia Prague", team(9728, "Slavia Prague")),
            (7, "Zenit St. Petersburg", team(9803, "Zenit")),
        ];
        let dir = tempfile::tempdir().unwrap();
        let save = clubs.each_ref().map(|(id, name, _)| (*id, *name));
        let catalog = clubs.map(|(_, _, team)| team);
        let index = build(dir.path(), &save, &catalog, "s");
        for (id, name) in [
            (1, "Al-Hilal"),
            (2, "Legia Warsaw"),
            (3, "Red Bull Salzburg"),
            (4, "Deportivo A Coruña"),
            (5, "Kilmarnock F.C."),
            (6, "Slavia Praha"),
            (7, "Zenit Saint Petersburg"),
        ] {
            assert_eq!(index.resolve_name(name), NameResolution::Team(id), "{name}");
        }
        for other in ["Red Bull Bragantino", "Legia Warsaw II", "St. Hilal"] {
            assert!(!matches!(
                index.resolve_name(other),
                NameResolution::Team(_)
            ));
        }
    }

    /// `Barnsley` reads like `Burnley`, but FotMob has both.
    #[test]
    fn a_club_of_a_similar_name_is_another_one() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[(378, "Burnley FC"), (71135, "FC Istiqlol Dushanbe")],
            &[
                team(8191, "Burnley"),
                team(8283, "Barnsley"),
                team(1405, "Istiklol"),
            ],
            "s",
        );
        assert_eq!(index.resolve_name("Barnsley"), NameResolution::Outside);
        assert_eq!(index.resolve_name("Burnley"), NameResolution::Team(378));
        // No FotMob club is known for this one, and it may be spelled so.
        assert_eq!(index.resolve_name("Istiklol"), NameResolution::Unresolved);

        // Which of the two Burnleys it is, nobody knows: perhaps neither.
        let index = build(
            dir.path(),
            &[(378, "Burnley FC")],
            &[
                team(8191, "Burnley"),
                team(8192, "Burnley"),
                team(8283, "Barnsley"),
            ],
            "s",
        );
        assert_eq!(index.resolve_name("Barnsley"), NameResolution::Unresolved);
    }

    #[test]
    fn a_number_makes_no_other_club_but_a_second_team() {
        let dir = tempfile::tempdir().unwrap();
        let save = [
            (436, "FSV Mainz 05"),
            (4151, "Columbus Crew"),
            (258, "Athletic Bilbao"),
        ];
        let index = build(dir.path(), &save, &[], "s");
        for (name, verdict) in [
            ("1. FSV Mainz 05", NameResolution::Team(436)),
            ("Columbus Crew 2", NameResolution::Unresolved),
            ("Bilbao Athletic", NameResolution::Unresolved),
        ] {
            assert_eq!(index.resolve_name(name), verdict, "{name}");
        }
    }

    /// Letters of other scripts are left out of a [`club_key`], which makes
    /// all such names the same.
    #[test]
    fn names_in_another_script_are_not_one_club() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[(5, "横浜F・マリノス"), (6, "浦和レッズ")],
            &[],
            "s",
        );
        assert_eq!(
            index.resolve_name("鹿島アントラーズ"),
            NameResolution::Outside
        );
        assert_eq!(index.resolve_name("浦和レッズ"), NameResolution::Team(6));
    }

    #[test]
    fn a_common_word_is_no_telling_part_of_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let catalog: Vec<_> = (0..21)
            .map(|id| team(100 + id, &format!("Town{id} United")))
            .collect();
        let index = build(dir.path(), &[(5, "Buriram United")], &catalog, "s");
        let part = |a: &str, b: &str| {
            let part = index.telling_part(a, b)?;
            Some(part.words.join(" "))
        };
        assert_eq!(part("buriram united", "muangthong united"), None);
        assert_eq!(part("buriram", "buriram city").as_deref(), Some("buriram"));
        assert_eq!(
            part("rot buriram", "buriram city").as_deref(),
            Some("buriram")
        );
        // It is all there is to the name.
        assert_eq!(part("buriram united", "united").as_deref(), Some("united"));
    }

    /// A save club without a FotMob club does not make every other club unsure
    /// that is called `United` as well.
    #[test]
    fn a_common_word_makes_nobody_unsure() {
        let dir = tempfile::tempdir().unwrap();
        let save = [(68179, "Muangthong United FC"), (2450, "América Mineiro")];
        let mut catalog = vec![team(8677, "Peterborough United"), team(1757, "America MG")];
        let index = build(dir.path(), &save, &catalog, "s");
        assert!(!index.is_outside(8677, "Peterborough United"));
        for id in 0..20 {
            catalog.push(team(100 + id, &format!("Town{id} United")));
        }
        let index = build(dir.path(), &save, &catalog, "s");
        assert!(index.is_outside(8677, "Peterborough United"));
        assert!(!index.is_outside(1757, "America MG"));
    }

    /// Once each club a name resembles is known by its FotMob club, another
    /// FotMob club of such a name is none of the save's.
    #[test]
    fn a_fotmob_club_is_outside_when_no_save_club_is_left_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = build(
            dir.path(),
            &[
                (386, "Ipswich Town"),
                (106, "Newcastle United"),
                (5736, "Muang Thong United"),
                (9003, "Damac FC"),
                (9005, "Al Okhdood Club"),
            ],
            &[
                team(9902, "Ipswich Town"),
                team(10261, "Newcastle United"),
                team(8346, "Luton Town"),
                team(8597, "Newcastle Jets"),
                team(56453, "Toronto Fc"),
            ],
            "s",
        );
        // Neither "FC" nor "Al" makes one club of two.
        for (id, other) in [
            (8346, "Luton Town"),
            (56453, "Toronto FC"),
            (1_787_233, "Al Diriyah"),
        ] {
            assert!(index.is_outside(id, other), "{other}");
        }
        for other in ["Luton Town", "Newcastle Jets", "Toronto FC"] {
            assert_eq!(index.resolve_name(other), NameResolution::Outside);
        }
        assert!(!index.is_outside(102_028, "Al Akhdoud"));
        assert!(!index.is_outside(102_029, "Damak"));
        // Second teams are not told from the first by the save.
        assert!(!index.is_outside(1_234_567, "Ipswich Town II"));
        assert!(!index.is_outside(1_234_568, "Ipswich Town U21"));
        assert!(!index.is_outside(9902, "Ipswich Town"));
        // Nobody knows which FotMob club Muang Thong United is.
        assert!(!index.is_outside(1_552_577, "Muangthong United"));
        index.deny(1_552_577, 5736);
        assert!(index.is_outside(1_552_577, "Muangthong United"));
    }

    /// Athletic Bilbao is "Athletic Club" to FotMob, and so is a Brazilian
    /// club of the save to itself.
    #[test]
    fn a_name_two_save_clubs_go_by_is_unsure() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = build(
            dir.path(),
            &[(258, "Athletic Bilbao"), (5973, "Athletic Club")],
            &[team(8315, "Athletic Bilbao")],
            "s",
        );
        assert_eq!(
            index.resolve_name("Athletic Club"),
            NameResolution::Team(5973)
        );
        index.note_names(&ClubPage {
            team_id_fotmob: 8315,
            name: "Athletic Club".to_owned(),
            short_name: "Athletic Club".to_owned(),
            ..ClubPage::default()
        });
        index.rebuild_aliases();
        assert_eq!(
            index.resolve_name("Athletic Club"),
            NameResolution::Unresolved
        );
        assert_eq!(
            index.resolve_name("Athletic Bilbao"),
            NameResolution::Team(258)
        );
    }

    #[test]
    fn names_are_judged_anew_once_a_binding_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = build(
            dir.path(),
            &[(10, "Rhône Alpes Blue")],
            &[team(9748, "Lyon")],
            "s",
        );
        assert_eq!(index.resolve_name("Lyon"), NameResolution::Outside);
        let page = ClubPage {
            team_id_fotmob: 9748,
            name: "Lyon".to_owned(),
            ..ClubPage::default()
        };
        index.adopt(&page, 10, Some(90.0));
        index.rebuild_aliases();
        assert_eq!(index.resolve_name("Lyon"), NameResolution::Team(10));
        index.deny(9748, 10);
        index.rebuild_aliases();
        assert_eq!(index.resolve_name("Lyon"), NameResolution::Outside);
    }

    #[test]
    fn a_name_in_full_beats_one_without_its_affix() {
        let dir = tempfile::tempdir().unwrap();
        let index = build(
            dir.path(),
            &[
                (1246, "Botafogo"),
                (5139, "Botafogo FC"),
                (108, "FC Barcelona"),
                (4231, "Barcelona SC"),
            ],
            &[],
            "s",
        );
        assert_eq!(index.resolve_name("Botafogo"), NameResolution::Team(1246));
        assert_eq!(
            index.resolve_name("Botafogo FC"),
            NameResolution::Team(5139)
        );
        assert_eq!(index.resolve_name("Barcelona"), NameResolution::Unresolved);
        assert_eq!(
            index.resolve_name("Barcelona SC"),
            NameResolution::Team(4231)
        );
    }

    #[test]
    fn learned_bindings_round_trip_per_save_scope_and_only_save_writes() {
        let dir = tempfile::tempdir().unwrap();
        let squad = players(0, 20);
        let (rosters, names) = rosters_of(&[(1, &squad)]);
        let pes = [(1, "FC Bayern München")];
        let catalog = [team(9823, "Bayern Munich")];
        let cache = dir.path().join("club_identity_cache.json");

        let mut index = build(dir.path(), &pes, &catalog, "save-a");
        let evidence = index.prepare_rosters(&rosters, &names);
        index.learn_from_snapshot(
            &snapshot(9823, "Bayern Munich", &only_names(&squad)),
            &evidence,
        );
        assert!(!cache.exists(), "learning must not write; only save() does");
        index.save().unwrap();
        build(dir.path(), &pes, &catalog, "save-b").save().unwrap();

        let text = std::fs::read_to_string(&cache).unwrap();
        assert_eq!(
            text,
            "{\n  \"save-a\": {\n    \"9823\": 1\n  },\n  \"save-b\": {}\n}\n"
        );
        let reloaded = build(dir.path(), &pes, &catalog, "save-a");
        assert_eq!(reloaded.pes_for_fotmob(9823), Some(1));
        assert_eq!(reloaded.entries()[0].source, IdentitySource::SquadOverlap);
        assert_eq!(
            build(dir.path(), &pes, &catalog, "save-b").pes_for_fotmob(9823),
            None
        );
        assert!(
            build(dir.path(), &[(2, "Other Club")], &catalog, "save-a")
                .entries()
                .is_empty()
        );
    }

    #[test]
    fn unreadable_cache_is_ignored_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("club_identity_cache.json");
        std::fs::write(&cache, "{not json").unwrap();
        let index = build(dir.path(), &[(1, "Alpha")], &[], "s");
        assert!(index.entries().is_empty());
        index.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&cache).unwrap(),
            "{\n  \"s\": {}\n}\n"
        );
    }
}
