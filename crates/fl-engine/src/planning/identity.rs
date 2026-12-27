//! Which save player a member of a live squad or the player of a transfer is.
//!
//! A squad member is looked for on the roster of the own club first, then at
//! the other clubs the news about him names, then in the whole save. The
//! further away, the more must agree: see [`Evidence`]. Nobody is identified
//! by facts alone, and of two equally good candidates neither is taken.
//!
//! The player of a transfer is who the live squads say he is. Someone in none
//! of them is looked for at the two clubs, then by the exact name.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use fl_sources::model::{SquadMember, SquadSnapshot, Transfer};
use fl_text::fold_text;

use super::ports::{ClubIdentity, PlayerHit, PlayerMatcher};
use super::reports::Reports;
use super::teams::resolve_snapshot_club;
use super::types::RosterMap;
use crate::matcher::{AgeScale, Comparison, Link, NameLink, PersonFacts, Words};

/// Current shirt number per player per team, positive numbers only.
pub type ShirtNumbers = HashMap<u32, HashMap<u32, u32>>;

/// A word this many players have in their names at most tells who is meant.
const MAX_PLAYERS_OF_RARE_WORD: usize = 8;
/// The same for any word of a name, where the other words differ.
const MAX_PLAYERS_OF_RARE_PART: usize = 2;
/// Roughly how many players a game has.
const PLAYERS_IN_GAME: f64 = 25_000.0;
/// Players who would have a name by chance, for one thing to speak against its
/// owner. For each further thing it must be as much rarer again.
const RARE_NAME: f64 = 0.1;

/// Ids are given in order. Whoever has one below this was in the game by 2007,
/// as its legends are, and is not younger than [`LEAST_AGE_OF_OLD_ID`] today.
const FIRST_NEW_ID: u32 = 10_000;
const LEAST_AGE_OF_OLD_ID: u32 = 35;

/// Minimum members for a snapshot to count as a squad.
pub const MIN_SQUAD_MEMBERS: usize = 11;

/// One sighting of a FotMob player inside a complete snapshot.
#[derive(Debug, Clone, Copy)]
pub struct Observation<'a> {
    pub fotmob_team_id: i64,
    pub club_name: &'a str,
    pub member: &'a SquadMember,
}

/// FotMob player id → sightings, in first-seen order (the order moves are
/// planned in).
#[derive(Debug, Default)]
pub struct IdentityMap<'a> {
    order: Vec<i64>,
    map: HashMap<i64, Vec<Observation<'a>>>,
    /// The FotMob clubs whose whole squads were seen.
    squads: HashSet<i64>,
}

impl<'a> IdentityMap<'a> {
    /// Players without a positive FotMob id are skipped.
    pub fn from_snapshots(snapshots: &'a [SquadSnapshot]) -> Self {
        let mut identity = Self::default();
        for snapshot in snapshots {
            if snapshot.complete {
                identity.squads.insert(snapshot.team_id_fotmob);
            }
            for member in &snapshot.members {
                let Some(player_id) = positive(member.player_id_fotmob) else {
                    continue;
                };
                identity
                    .map
                    .entry(player_id)
                    .or_insert_with(|| {
                        identity.order.push(player_id);
                        Vec::new()
                    })
                    .push(Observation {
                        fotmob_team_id: snapshot.team_id_fotmob,
                        club_name: &snapshot.club_name,
                        member,
                    });
            }
        }
        identity
    }

    /// `(fotmob player id, sightings)` in first-seen order.
    pub fn iter(&self) -> impl Iterator<Item = (i64, &[Observation<'a>])> {
        self.order.iter().map(|id| (*id, self.map[id].as_slice()))
    }

    /// The FotMob clubs whose squads have this FotMob player.
    pub fn clubs_of(&self, fotmob_player_id: i64) -> impl Iterator<Item = i64> {
        let sightings = self.map.get(&fotmob_player_id);
        sightings.into_iter().flatten().map(|o| o.fotmob_team_id)
    }

    /// Whether this FotMob club's whole squad was seen.
    pub fn has_squad_of(&self, fotmob_team_id: i64) -> bool {
        self.squads.contains(&fotmob_team_id)
    }
}

pub(super) fn positive(value: Option<i64>) -> Option<i64> {
    value.filter(|&v| v > 0)
}

pub(super) fn positive_u32(value: Option<u32>) -> Option<u32> {
    value.filter(|&v| v > 0)
}

/// What [`identify_squads`] reads.
pub struct SquadInput<'a> {
    pub matcher: &'a dyn PlayerMatcher,
    /// Minimum player-name confidence (0–100).
    pub threshold: f64,
    pub snapshots: &'a [SquadSnapshot],
    pub club_identity: Option<&'a dyn ClubIdentity>,
    pub club_ids: &'a HashSet<u32>,
    /// Every team's players as saved.
    pub rosters: &'a RosterMap,
    pub shirt_numbers: Option<&'a ShirtNumbers>,
    /// They tell the clubs a member may still be registered at.
    pub reports: &'a Reports<'a>,
    /// FotMob player id → save player, as far as the transfer log knows.
    pub logged: &'a HashMap<i64, u32>,
}

/// Who the members of the live squads are.
#[derive(Debug, Default)]
pub struct SquadIdentities {
    /// FotMob player id → save player. No player stands for two people.
    pub fotmob_to_pes: HashMap<i64, u32>,
    pub pes_to_fotmob: HashMap<u32, i64>,
    /// FotMob player id → the save's name of the player.
    pub names: HashMap<i64, String>,
    /// Every FotMob player in the whole live squad of a save club, identified
    /// or not. Who only played last there is less well known.
    pub listed: HashSet<i64>,
    /// Each save club's live squad as save players.
    pub live_squad_ids: HashMap<u32, HashSet<u32>>,
    /// Players of each club who may be one of the members nobody was found
    /// for: neither in the live squad for certain, nor missing from it.
    pub undecided: HashMap<u32, HashSet<u32>>,
    /// Players of each club who are like a member nobody was found for in
    /// everything but the name, with the name of that member. FotMob calls
    /// `Pedro Gonçalves` by his nickname, `Pote`.
    pub other_names: HashMap<u32, HashMap<u32, String>>,
    /// How the game's ages relate to today's.
    pub ages: AgeScale,
}

/// Identify the members of every live squad of a save club.
pub fn identify_squads(input: &SquadInput<'_>) -> SquadIdentities {
    let mut search = Search::new(input);
    search.on_own_rosters();
    search.at_other_clubs();
    search.in_the_whole_save();
    search.finish()
}

/// What points at a player besides the name and the facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Nothing,
    /// An earlier update, or an earlier round of this one, took him for the
    /// person. It may have been wrong.
    Log,
    /// News names his club.
    News,
    /// He wears the person's number at the person's club.
    Shirt,
}

/// Why a person is taken for a save player, surest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    // On the roster of the person's club or of another in the news.
    /// The same name of several words, in whatever order.
    SameName,
    WholeNameAndShirt,
    WholeName,
    OneWordAndShirt,
    /// The same name, which is a single word.
    SameWord,
    OneWord,
    PartOfNameAndShirt,
    FamilyName,
    /// A word of the name that hardly anyone else has, or some word where news
    /// names his club.
    SharedWord,
    // Anywhere in the save.
    SameNameElsewhere,
    WholeNameElsewhere,
    OneWordElsewhere,
}

impl Evidence {
    /// What speaks for a player on the roster of the person's club, if
    /// anything. The numbers were tried on some 9,500 pairs of a full update.
    fn on_roster(
        same_name: bool,
        several_words: bool,
        NameLink { link, firm }: NameLink,
        facts: &Comparison,
        mark: Mark,
    ) -> Option<Self> {
        let marked = matches!(mark, Mark::News | Mark::Shirt);
        let agree = facts.differing == 0;
        let nearly_agree = facts.differing <= 1;
        let position_fits = facts.position_fits == Some(true);
        Some(match link {
            _ if same_name && several_words => Self::SameName,
            // Positions are loose, but better than nothing.
            _ if facts.known < 3 && facts.position_fits == Some(false) && !marked => return None,
            Link::Spelling if facts.known < 2 => return None,
            Link::WholeName | Link::Spelling if marked && nearly_agree => Self::WholeNameAndShirt,
            Link::WholeName | Link::Spelling if agree || nearly_agree && firm => Self::WholeName,
            Link::OneWord if marked && nearly_agree => Self::OneWordAndShirt,
            Link::OneWord if same_name && nearly_agree => Self::SameWord,
            // The height is what providers often lack.
            Link::OneWord
                if agree
                    && (facts.complete || facts.known == 2 && position_fits)
                    && (firm || position_fits) =>
            {
                Self::OneWord
            }
            // Relatives and namesakes do not wear one number at one club.
            Link::FamilyName | Link::SharedWord
                if mark == Mark::Shirt
                    && (agree && facts.known >= 2
                        || nearly_agree && facts.known == 3 && !facts.age_differs) =>
            {
                Self::PartOfNameAndShirt
            }
            // Many have two countries.
            Link::FamilyName
                if facts.known == 3
                    && (agree && facts.position_fits != Some(false)
                        || nearly_agree && facts.country_differs && position_fits) =>
            {
                Self::FamilyName
            }
            Link::SharedWord
                if matches!(mark, Mark::Log | Mark::News)
                    && agree
                    && facts.known == 3
                    && position_fits =>
            {
                Self::SharedWord
            }
            _ => return None,
        })
    }

    /// The same name counts in full.
    fn confidence(self) -> f64 {
        match self {
            Self::SameName | Self::SameWord | Self::SameNameElsewhere => 100.0,
            Self::WholeNameAndShirt | Self::WholeName | Self::WholeNameElsewhere => 95.0,
            _ => 90.0,
        }
    }

    /// How many facts may differ between two people of the same name for that
    /// name to rule this evidence out. `None`: it holds against namesakes.
    fn yields_to_namesakes(self) -> Option<u8> {
        match self {
            Self::OneWord => Some(0),
            Self::PartOfNameAndShirt | Self::FamilyName | Self::SharedWord => Some(1),
            _ => None,
        }
    }
}

/// Somebody a source names.
pub(super) struct Person<'a> {
    name: &'a str,
    folded: String,
    words: Words,
    facts: PersonFacts<'a>,
    age: u32,
}

impl<'a> Person<'a> {
    fn new(
        name: &'a str,
        positions: &[String],
        usual_position: &'a String,
        country: &'a str,
        height: u32,
        age: u32,
    ) -> Self {
        let positions = if positions.is_empty() {
            std::slice::from_ref(usual_position)
        } else {
            positions
        };
        Self {
            name,
            folded: fold_text(name),
            words: Words::of(name),
            facts: PersonFacts::new(positions, country, height, age),
            age,
        }
    }

    fn may_be_called(&self, other: &Person<'_>) -> bool {
        other
            .words
            .link(&self.words)
            .is_some_and(|link| link.link >= Link::FamilyName)
    }

    pub(super) fn of_transfer(transfer: &'a Transfer) -> Self {
        let Transfer {
            player_name,
            position,
            age,
            ..
        } = transfer;
        Self::new(player_name, &[], position, "", 0, *age)
    }
}

/// Compares people to save players.
#[derive(Clone, Copy)]
pub(super) struct Judge<'a> {
    pub matcher: &'a dyn PlayerMatcher,
    /// Minimum player-name confidence (0–100).
    pub threshold: f64,
    pub ages: AgeScale,
}

impl Judge<'_> {
    fn compare(&self, person: &Person<'_>, player: u32) -> Comparison {
        self.matcher
            .player_facts(player)
            .compare(&person.facts, self.ages)
    }

    /// The words may come in another order.
    fn has_same_name(&self, person: &Person<'_>, player: u32) -> bool {
        self.has_exact_name(person, player)
            || self
                .matcher
                .known_names(player)
                .is_some_and(|names| names.has_words_of(&person.words))
    }

    fn has_exact_name(&self, person: &Person<'_>, player: u32) -> bool {
        let names = self.matcher.player_names(player);
        names.iter().any(|(folded, _)| *folded == person.folded)
    }

    /// What the names of a person and a player on the roster of the person's
    /// club, or of one in the news, have in common, and whether that makes
    /// them the same.
    fn on_roster(
        &self,
        person: &Person<'_>,
        player: u32,
        mark: Mark,
    ) -> Option<(NameLink, Option<Evidence>)> {
        let link = self.matcher.known_names(player)?.link(&person.words)?;
        let facts = self.compare(person, player);
        // Now and then FotMob is wrong about who keeps goal.
        if facts.other_kind && !(mark == Mark::Shirt && facts.differing == 0) {
            return None;
        }
        let evidence = Evidence::on_roster(
            self.has_same_name(person, player),
            person.words.is_several(),
            link,
            &facts,
            mark,
        );
        let is_rare = || {
            facts.known == 3
                && facts.differing == 0
                && facts.position_fits != Some(false)
                && self.share_rare_word(person, player)
        };
        let evidence = evidence.or_else(|| is_rare().then_some(Evidence::SharedWord));
        Some((link, evidence.filter(|&evidence| self.is_enough(evidence))))
    }

    /// Hardly anyone in the game but the player has a word of the person's
    /// name: `Rwan Cruz` is `Rwan Seco`.
    fn share_rare_word(&self, person: &Person<'_>, player: u32) -> bool {
        person.words.iter().any(|word| {
            let players = self.matcher.players_with_word(word);
            players.len() <= MAX_PLAYERS_OF_RARE_PART && players.contains(&player)
        })
    }

    /// How many players would have the name by chance. Of a single word: how
    /// many others have it in theirs.
    fn namesakes(&self, name: &Words) -> f64 {
        let players = |word| self.matcher.players_with_word(word).len() as f64;
        if name.is_several() {
            let shares = name.iter().map(|word| players(word) / PLAYERS_IN_GAME);
            shares.product::<f64>() * PLAYERS_IN_GAME
        } else {
            name.iter().map(|word| players(word) - 1.0).sum()
        }
    }

    fn is_enough(&self, evidence: Evidence) -> bool {
        evidence.confidence() >= self.threshold
    }

    /// Whether a report that `person` left a club may well mean this player,
    /// one of the club who is missing there.
    pub(super) fn may_be_reported(&self, person: &Person<'_>, player: u32) -> bool {
        let link = self
            .matcher
            .known_names(player)
            .and_then(|names| names.link(&person.words));
        let facts = self.compare(person, player);
        let is_whole = link.is_some_and(|link| link.link == Link::WholeName && link.firm);
        let is_alike = link.is_some_and(|link| link.link >= Link::Spelling);
        self.has_exact_name(person, player)
            || is_whole && facts.differing <= 1 && !facts.other_kind
            || is_alike && facts.differing == 0 && facts.position_fits != Some(false)
    }

    /// The names have more in common than some word.
    pub(super) fn names_agree(&self, person: &Person<'_>, player: u32) -> bool {
        self.matcher
            .known_names(player)
            .and_then(|names| names.link(&person.words))
            .is_some_and(|link| link.link > Link::SharedWord)
    }

    /// The players of the person's name who may be him, wherever they are.
    ///
    /// Of the full names only one player in the game has, 97% are the same
    /// person on FotMob, whatever the positions say. Of `Carlos Eduardo`,
    /// hardly any are where something differs.
    fn of_same_name(&self, person: &Person<'_>, is_registered: impl Fn(u32) -> bool) -> Vec<u32> {
        let several_words = person.words.is_several();
        let candidates = self.matcher.players_with_words(&person.words);
        let namesakes = self.namesakes(&person.words);
        let is_only_one = candidates.len() == 1 && namesakes < RARE_NAME;
        let may_be_him = |&player: &u32| {
            let facts = self.compare(person, player);
            let position_fits = facts.position_fits == Some(true);
            let misplaced = facts.position_fits == Some(false);
            let all_known = facts.known == 3;
            let fits = match facts.differing {
                0 if several_words => is_only_one || all_known || !misplaced,
                // A single word is too little to tell without the facts.
                0 => {
                    all_known
                        || !misplaced && (is_only_one || facts.known < 2 && is_registered(player))
                }
                1 if several_words && all_known => {
                    position_fits || self.has_exact_name(person, player)
                }
                1 => is_only_one && !facts.age_differs && position_fits,
                _ => false,
            };
            let against = facts.differing + u8::from(misplaced);
            let is_rare = against == 0 || namesakes < RARE_NAME.powi(against.into());
            let is_legend = player < FIRST_NEW_ID && (1..LEAST_AGE_OF_OLD_ID).contains(&person.age);
            fits && is_rare && !is_legend && !facts.other_kind
        };
        candidates.iter().copied().filter(may_be_him).collect()
    }

    /// The player a transfer is about, by name: on the roster of the club he
    /// leaves, on that of the club he joins (the save may be ahead of the
    /// news), or anywhere by the exact name. `is_someone_else` rules players
    /// out.
    pub(super) fn find(
        &self,
        person: &Person<'_>,
        source: &[u32],
        destination: &[u32],
        is_registered: impl Fn(u32) -> bool,
        is_someone_else: impl Fn(u32) -> bool,
    ) -> PlayerHit {
        for (roster, least) in [
            (source, Evidence::OneWord),
            (destination, Evidence::WholeName),
        ] {
            let mut candidates: Vec<(Evidence, Doubt, u32)> = roster
                .iter()
                .copied()
                .filter(|&player| player != 0 && !is_someone_else(player))
                .filter_map(|player| {
                    let (NameLink { link, .. }, evidence) =
                        self.on_roster(person, player, Mark::News)?;
                    let evidence = evidence?;
                    let facts = self.compare(person, player);
                    // The game has many a full-back in midfield, but transfers
                    // tell little else to rule out a relative or a namesake.
                    let is_named_so = || {
                        self.has_exact_name(person, player)
                            || link == Link::WholeName && self.share_rare_word(person, player)
                    };
                    let fits = evidence == Evidence::SameName
                        || evidence <= least
                            && (facts.position_fits != Some(false)
                                || facts.differing == 0 && is_named_so());
                    fits.then_some((evidence, Doubt::of(&facts), player))
                })
                .collect();
            candidates.sort_unstable();
            candidates.dedup();
            if let Some(&(evidence, doubt, player)) = candidates.first() {
                let is_tied = candidates
                    .get(1)
                    .is_some_and(|other| (other.0, other.1) == (evidence, doubt));
                return if is_tied {
                    PlayerHit::none(evidence.confidence())
                } else {
                    self.hit(player, evidence)
                };
            }
        }
        let elsewhere = self.of_same_name(person, is_registered);
        match elsewhere.as_slice() {
            &[player] if !is_someone_else(player) => self.hit(player, Evidence::SameNameElsewhere),
            [] => PlayerHit::none(0.0),
            _ => PlayerHit::none(Evidence::SameNameElsewhere.confidence()),
        }
    }

    fn hit(&self, player: u32, evidence: Evidence) -> PlayerHit {
        PlayerHit {
            id: Some(player),
            name: self.name_of(player).to_owned(),
            confidence: evidence.confidence(),
        }
    }

    pub(super) fn name_of(&self, player: u32) -> &str {
        self.matcher
            .player_names(player)
            .first()
            .map_or("", |(_, name)| name)
    }
}

/// Somebody in the live squads, possibly in several of them (a player on loan).
struct Member<'a> {
    fotmob_id: Option<i64>,
    person: Person<'a>,
    /// The save clubs that list the person, with the shirt number there.
    clubs: Vec<(u32, Option<u32>)>,
    /// One of them shows its whole squad.
    is_in_whole_squad: bool,
    /// Save clubs the person left or joined according to the news, where the
    /// save may still have him.
    other_clubs: BTreeSet<u32>,
}

/// What speaks against two being one person, given the same [`Evidence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Doubt {
    differing_facts: u8,
    other_position: bool,
}

impl Doubt {
    fn of(facts: &Comparison) -> Self {
        Self {
            differing_facts: facts.differing,
            other_position: facts.position_fits == Some(false),
        }
    }
}

/// A member and the save player this may be.
struct Pair {
    evidence: Evidence,
    member: usize,
    player: u32,
    doubt: Doubt,
}

/// The least doubt seen, and how often.
#[derive(Default)]
struct Best(Option<(Doubt, usize)>);

impl Best {
    fn see(&mut self, doubt: Doubt) {
        self.0 = match self.0 {
            Some((best, count)) if best == doubt => Some((best, count + 1)),
            Some((best, count)) if best < doubt => Some((best, count)),
            _ => Some((doubt, 1)),
        };
    }

    fn is_only(&self, doubt: Doubt) -> bool {
        self.0 == Some((doubt, 1))
    }
}

struct Search<'a> {
    input: &'a SquadInput<'a>,
    judge: Judge<'a>,
    /// Players at any club of the save.
    registered: HashSet<u32>,
    members: Vec<Member<'a>>,
    /// Folded name → members.
    by_name: HashMap<String, Vec<usize>>,
    player_of: HashMap<usize, u32>,
    member_of: HashMap<u32, usize>,
    /// `(club, member, player)`: members who may be a player of their club, by
    /// a name that resembles his, or a word of it and all the facts.
    similar: Vec<(u32, usize, u32)>,
}

impl<'a> Search<'a> {
    fn new(input: &'a SquadInput<'a>) -> Self {
        let mut members: Vec<Member<'a>> = Vec::new();
        let mut by_id: HashMap<i64, usize> = HashMap::new();
        for snapshot in input.snapshots {
            let club = positive(Some(snapshot.team_id_fotmob)).and_then(|id| {
                resolve_snapshot_club(input.matcher, input.club_identity, id, &snapshot.club_name)
            });
            let Some(club) = club.filter(|id| input.club_ids.contains(id)) else {
                continue;
            };
            for member in &snapshot.members {
                let fotmob_id = positive(member.player_id_fotmob);
                let at = match fotmob_id.and_then(|id| by_id.get(&id)) {
                    Some(&at) => at,
                    None => {
                        members.push(Member {
                            fotmob_id,
                            person: Person::new(
                                &member.player_name,
                                &member.positions,
                                &member.position,
                                &member.country,
                                member.height,
                                member.age,
                            ),
                            clubs: Vec::new(),
                            is_in_whole_squad: false,
                            other_clubs: BTreeSet::new(),
                        });
                        let at = members.len() - 1;
                        by_id.extend(fotmob_id.map(|id| (id, at)));
                        at
                    }
                };
                let shirt = member.shirt_number.filter(|&number| number > 0);
                members[at].clubs.push((club, shirt));
                members[at].is_in_whole_squad |= snapshot.complete;
            }
        }
        let mut by_club: HashMap<u32, Vec<usize>> = HashMap::new();
        for (at, member) in members.iter().enumerate() {
            for &(club, _) in &member.clubs {
                by_club.entry(club).or_default().push(at);
            }
        }
        for report in input.reports.iter() {
            let clubs = [report.from, report.to]
                .map(|side| side.team().filter(|club| input.club_ids.contains(club)));
            let clubs = || clubs.into_iter().flatten();
            let named: Vec<usize> = match positive(report.transfer.player_id_fotmob) {
                Some(id) => by_id.get(&id).copied().into_iter().collect(),
                // Whoever has such a name at one of the two clubs.
                None => clubs()
                    .filter_map(|club| by_club.get(&club))
                    .flatten()
                    .copied()
                    .filter(|&at| members[at].person.may_be_called(&report.person))
                    .collect(),
            };
            for at in named {
                let member = &mut members[at];
                for club in clubs() {
                    if member.clubs.iter().all(|&(listed, _)| listed != club) {
                        member.other_clubs.insert(club);
                    }
                }
            }
        }
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (at, member) in members.iter().enumerate() {
            let name = member.person.folded.clone();
            by_name.entry(name).or_default().push(at);
        }
        Self {
            input,
            judge: Judge {
                matcher: input.matcher,
                threshold: input.threshold,
                ages: AgeScale::default(),
            },
            registered: input.rosters.values().flatten().copied().collect(),
            members,
            by_name,
            player_of: HashMap::new(),
            member_of: HashMap::new(),
            similar: Vec::new(),
        }
    }

    fn roster(&self, club: u32) -> impl Iterator<Item = u32> + use<'a> {
        let roster = self.input.rosters.get(&club).map_or(&[][..], Vec::as_slice);
        roster.iter().copied().filter(|&player| player != 0)
    }

    fn is_free(&self, member: usize, player: u32) -> bool {
        !self.player_of.contains_key(&member) && !self.member_of.contains_key(&player)
    }

    fn compare(&self, member: usize, player: u32) -> Comparison {
        self.judge.compare(&self.members[member].person, player)
    }

    /// Every fact is known and agrees, and the position does not speak against
    /// it.
    fn fits_in_everything(&self, member: usize, player: u32) -> bool {
        let facts = self.compare(member, player);
        facts.known == 3 && facts.differing == 0 && facts.position_fits != Some(false)
    }

    /// The two are alike in everything but maybe the name.
    fn is_the_very_same(&self, member: usize, player: u32) -> bool {
        let facts = self.compare(member, player);
        facts.exact && facts.position_fits == Some(true)
    }

    /// Everyone on the roster of the own club: first the people of the same
    /// name, who also tell how old the game is, then the others.
    ///
    /// The other clubs come first too as far as the name is the same: a
    /// namesake who takes over from somebody who left is not him.
    fn on_own_rosters(&mut self) {
        let mut same_name = Vec::new();
        for (at, member) in self.members.iter().enumerate() {
            let person = &member.person;
            if !person.words.is_several() {
                continue;
            }
            let own = member.clubs.iter().map(|&(club, _)| club);
            for club in own.chain(member.other_clubs.iter().copied()) {
                let of_the_name = self.roster(club).filter(|&player| {
                    self.judge.has_same_name(person, player)
                        && !self.judge.compare(person, player).other_kind
                });
                same_name.extend(of_the_name.map(|player| (at, player)));
            }
        }
        self.judge.ages = AgeScale::measure(same_name.iter().map(|&(at, player)| {
            let known = self.input.matcher.player_facts(player);
            (self.members[at].person.age, known.age)
        }));
        let same_name = same_name
            .into_iter()
            .filter(|&(at, player)| !self.is_another_member(at, player))
            .map(|(at, player)| self.pair(Evidence::SameName, at, player));
        self.settle(same_name.collect());

        let mut pairs = Vec::new();
        let mut similar = Vec::new();
        for (at, member) in self.members.iter().enumerate() {
            let logged = member.fotmob_id.and_then(|id| self.input.logged.get(&id));
            for &(club, shirt) in &member.clubs {
                let numbers = self.input.shirt_numbers.and_then(|all| all.get(&club));
                let mark = |player: u32| match numbers.and_then(|all| all.get(&player)) {
                    Some(&number) if shirt == Some(number) => Mark::Shirt,
                    _ if logged == Some(&player) => Mark::Log,
                    _ => Mark::Nothing,
                };
                for (player, link, pair) in self.on_roster(at, club, mark) {
                    pairs.extend(pair);
                    if link.link >= Link::FamilyName || self.fits_in_everything(at, player) {
                        similar.push((club, at, player));
                    }
                }
            }
        }
        self.similar = similar;
        self.settle(pairs);
    }

    /// Everyone still, or already, at another club the news names.
    fn at_other_clubs(&mut self) {
        let mut pairs = Vec::new();
        for (at, member) in self.members.iter().enumerate() {
            for &club in &member.other_clubs {
                let found = self.on_roster(at, club, |_| Mark::News);
                pairs.extend(found.into_iter().filter_map(|(_, _, pair)| pair));
            }
        }
        self.settle(pairs);
    }

    /// The free players of a roster whose name has something in common with
    /// the member's, and whether that makes them the member.
    fn on_roster(
        &self,
        at: usize,
        club: u32,
        mark: impl Fn(u32) -> Mark,
    ) -> Vec<(u32, NameLink, Option<Pair>)> {
        let person = &self.members[at].person;
        self.roster(club)
            .filter(|&player| self.is_free(at, player))
            .filter_map(|player| {
                let (link, evidence) = self.judge.on_roster(person, player, mark(player))?;
                if self.is_another_member(at, player) {
                    return None;
                }
                let evidence = evidence
                    .filter(|&evidence| !self.has_namesake(at, player, evidence, link.firm));
                let pair = evidence.map(|evidence| self.pair(evidence, at, player));
                Some((player, link, pair))
            })
            .collect()
    }

    /// The other members who go by exactly the name of the player.
    fn others_of_the_name(&self, at: usize, player: u32) -> impl Iterator<Item = usize> {
        self.input
            .matcher
            .player_names(player)
            .iter()
            .filter_map(|(folded, _)| self.by_name.get(folded))
            .flatten()
            .copied()
            .filter(move |&other| other != at)
    }

    /// The facts tell that the player is not the member but another one of
    /// exactly that name, wherever he plays now.
    fn is_another_member(&self, at: usize, player: u32) -> bool {
        self.compare(at, player).differing > 1
            && self.others_of_the_name(at, player).any(|other| {
                let facts = self.compare(other, player);
                facts.known == 3 && facts.differing == 0
            })
    }

    /// Somebody else goes by exactly the name of the player or the member and
    /// fits as well: too much doubt for this evidence. Whoever wears the
    /// member's number at his club and has one of his names, not just a
    /// similar one, is not a namesake without a club.
    fn has_namesake(&self, at: usize, player: u32, evidence: Evidence, firm: bool) -> bool {
        let Some(may_differ) = evidence.yields_to_namesakes() else {
            return false;
        };
        let matcher = self.input.matcher;
        let is_another_member = self
            .others_of_the_name(at, player)
            .any(|other| self.compare(other, player).differing <= 1);
        let person = &self.members[at].person;
        let only_at_clubs = evidence == Evidence::PartOfNameAndShirt && firm;
        let is_another_player = || {
            person.words.is_several()
                && matcher
                    .players_with_words(&person.words)
                    .iter()
                    .any(|&other| {
                        other != player
                            && self.compare(at, other).differing <= may_differ
                            && (!only_at_clubs || self.registered.contains(&other))
                    })
        };
        is_another_member || is_another_player()
    }

    /// Everyone in the save, registered at a club or not.
    fn in_the_whole_save(&mut self) {
        let mut pairs = Vec::new();
        for (at, member) in self.members.iter().enumerate() {
            if self.player_of.contains_key(&at) {
                continue;
            }
            // Whoever fits best may be somebody else already. Then the member
            // is not in the save, rather than the next best.
            let same_name = self
                .judge
                .of_same_name(&member.person, |player| self.registered.contains(&player));
            if same_name.is_empty() {
                pairs.extend(self.of_similar_name(at));
            }
            for player in same_name {
                pairs.push(self.pair(Evidence::SameNameElsewhere, at, player));
            }
        }
        self.settle(pairs);
    }

    /// The players with all the words of the member's name, or the other way
    /// round, if every fact is known and agrees. A single word must also be a
    /// rare one, and the position fit. Whoever has the very name was refused
    /// already.
    fn of_similar_name(&self, at: usize) -> Vec<Pair> {
        let person = &self.members[at].person;
        let matcher = self.input.matcher;
        let mut found: BTreeMap<u32, Evidence> = BTreeMap::new();
        for word in person.words.iter() {
            let players = matcher.players_with_word(word);
            let is_rare = players.len() <= MAX_PLAYERS_OF_RARE_WORD;
            for &player in players {
                let facts = self.compare(at, player);
                if facts.known < 3
                    || facts.differing > 0
                    || facts.other_kind
                    || self.judge.has_same_name(person, player)
                {
                    continue;
                }
                let link = matcher
                    .known_names(player)
                    .and_then(|names| names.link(&person.words));
                let evidence = match link.map(|link| link.link) {
                    Some(Link::WholeName) => Evidence::WholeNameElsewhere,
                    Some(Link::OneWord) if is_rare && facts.position_fits == Some(true) => {
                        Evidence::OneWordElsewhere
                    }
                    _ => continue,
                };
                if self.judge.is_enough(evidence) {
                    let best = found.entry(player).or_insert(evidence);
                    *best = evidence.min(*best);
                }
            }
        }
        found
            .into_iter()
            .map(|(player, evidence)| self.pair(evidence, at, player))
            .collect()
    }

    fn pair(&self, evidence: Evidence, member: usize, player: u32) -> Pair {
        Pair {
            evidence,
            member,
            player,
            doubt: Doubt::of(&self.compare(member, player)),
        }
    }

    /// Go through the pairs, the surest evidence first, and accept each that
    /// fits both the member and the player better than any other.
    fn settle(&mut self, mut pairs: Vec<Pair>) {
        pairs.sort_by_key(|pair| (pair.evidence, pair.member, pair.player));
        pairs.dedup_by_key(|pair| (pair.evidence, pair.member, pair.player));
        for equally_sure in pairs.chunk_by(|a, b| a.evidence == b.evidence) {
            let free: Vec<&Pair> = equally_sure
                .iter()
                .filter(|pair| self.is_free(pair.member, pair.player))
                .collect();
            let mut members: HashMap<usize, Best> = HashMap::new();
            let mut players: HashMap<u32, Best> = HashMap::new();
            for pair in &free {
                members.entry(pair.member).or_default().see(pair.doubt);
                players.entry(pair.player).or_default().see(pair.doubt);
            }
            for pair in free {
                if members[&pair.member].is_only(pair.doubt)
                    && players[&pair.player].is_only(pair.doubt)
                {
                    self.player_of.insert(pair.member, pair.player);
                    self.member_of.insert(pair.player, pair.member);
                }
            }
        }
    }

    fn finish(self) -> SquadIdentities {
        let mut result = SquadIdentities {
            ages: self.judge.ages,
            ..SquadIdentities::default()
        };
        for (at, member) in self.members.iter().enumerate() {
            let listed = member.fotmob_id.filter(|_| member.is_in_whole_squad);
            result.listed.extend(listed);
            let player = self.player_of.get(&at).copied();
            for &(club, _) in &member.clubs {
                let live = result.live_squad_ids.entry(club).or_default();
                live.extend(player);
            }
            if let (Some(fotmob_id), Some(player)) = (member.fotmob_id, player) {
                result.fotmob_to_pes.insert(fotmob_id, player);
                result.pes_to_fotmob.insert(player, fotmob_id);
                let name = self.judge.name_of(player).to_owned();
                result.names.insert(fotmob_id, name);
            }
        }
        for &(club, member, player) in &self.similar {
            if self.is_free(member, player) {
                result.undecided.entry(club).or_default().insert(player);
            }
        }
        for (at, member) in self.members.iter().enumerate() {
            for &(club, _) in &member.clubs {
                let of_club = self.roster(club).filter(|&player| self.is_free(at, player));
                for player in of_club.filter(|&player| self.is_the_very_same(at, player)) {
                    let names = result.other_names.entry(club).or_default();
                    names.insert(player, member.person.name.to_owned());
                }
            }
        }
        result
    }
}
