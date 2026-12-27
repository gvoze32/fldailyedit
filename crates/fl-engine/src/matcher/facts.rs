//! What is known of a person besides the name, and whether two such
//! descriptions can be one person.
//!
//! Of 7,900 players who are certainly the same in the game and on FotMob, 88%
//! agree on country, height and age, 11% differ in one of them and 0.7% in
//! two. Of two random players 91% differ in two or more, and of two namesakes
//! 63%. So one difference means little, and two mean another person.

use super::position::{self, Category, Position};

/// The smallest difference in height that is more than rounding.
const HEIGHT_DIFFERS_CM: u32 = 5;
/// Years beyond the usual that alone make two people of a name. The game has
/// the age of one player in a thousand that wrong.
const YEARS_APART: i32 = 7;

/// What the game knows of a player. Empty and 0 mean unknown.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlayerFacts<'a> {
    pub(crate) position: Option<&'a Position>,
    /// The codes a provider may use for the player's country.
    pub(crate) countries: &'static [&'static str],
    pub(crate) height: u32,
    pub(crate) age: u32,
}

/// What a provider knows of a person. Empty and 0 mean unknown.
#[derive(Debug, Clone, Default)]
pub struct PersonFacts<'a> {
    /// Every position played, the usual one first. Labels that mean nothing
    /// to us are left out.
    positions: Vec<Position>,
    country: &'a str,
    height: u32,
    age: u32,
}

impl<'a> PersonFacts<'a> {
    pub fn new(positions: &[String], country: &'a str, height: u32, age: u32) -> Self {
        Self {
            positions: positions
                .iter()
                .filter_map(|p| Position::parse(p))
                .filter(|position| position.category() != Category::Unknown)
                .collect(),
            country,
            height,
            age,
        }
    }
}

/// How the ages of the game relate to today's: its database is as old as the
/// game, so everybody in it is some years younger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgeScale {
    /// Years today is ahead of the game.
    ahead: i32,
    /// Years two ages of one person may lie apart after that.
    slack: i32,
}

impl Default for AgeScale {
    /// Not measured: any age the game's database can plausibly hold goes.
    fn default() -> Self {
        Self { ahead: 0, slack: 4 }
    }
}

impl AgeScale {
    /// Known players it takes to measure a scale.
    const MIN_PLAYERS: usize = 11;

    /// The scale that fits known players, given as today's age and the
    /// game's.
    pub fn measure(ages: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let mut gaps: Vec<i32> = ages
            .into_iter()
            .filter(|&(today, game)| today > 0 && game > 0)
            .map(|(today, game)| today as i32 - game as i32)
            .collect();
        if gaps.len() < Self::MIN_PLAYERS {
            return Self::default();
        }
        gaps.sort_unstable();
        Self {
            ahead: gaps[gaps.len() / 2],
            slack: 1,
        }
    }

    /// Today's `age` as the game would have it; 0 stays unknown.
    pub fn in_game(&self, age: u32) -> u32 {
        match age {
            0 => 0,
            age => age.saturating_add_signed(-self.ahead).max(1),
        }
    }

    /// The game's `age` as of today; 0 stays unknown.
    pub fn today(&self, age: u32) -> u32 {
        match age {
            0 => 0,
            age => age.saturating_add_signed(self.ahead).max(1),
        }
    }
}

/// How the country, height and age of a person and a player compare.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Comparison {
    /// How many of the three both sides know.
    pub known: u8,
    /// How many of those differ. Ages far apart count twice.
    pub differing: u8,
    /// Nothing the game knows is left without a counterpart.
    pub complete: bool,
    /// All three are known and the very same, to the centimeter and the year.
    pub exact: bool,
    pub age_differs: bool,
    pub country_differs: bool,
    /// One of the two keeps goal and the other does not.
    pub other_kind: bool,
    /// Whether the person plays the player's position, or one close to it, if
    /// both are known. Positions are loose, so this is not among the facts.
    pub position_fits: Option<bool>,
}

impl PlayerFacts<'_> {
    pub fn compare(&self, person: &PersonFacts<'_>, ages: AgeScale) -> Comparison {
        let gap = person.age as i32 - self.age as i32 - ages.ahead;
        // (the game knows it, the provider knows it, they differ)
        let country = (
            !self.countries.is_empty(),
            !person.country.is_empty(),
            !self.countries.contains(&person.country),
        );
        let height = (
            self.height > 0,
            person.height > 0,
            self.height.abs_diff(person.height) >= HEIGHT_DIFFERS_CM,
        );
        let age = (self.age > 0, person.age > 0, gap.abs() > ages.slack);
        let far_apart = (age.0, age.1, gap.abs() >= ages.slack + YEARS_APART);
        let facts = [country, height, age];
        let is_known = |&&(game, provider, _): &&(bool, bool, bool)| game && provider;
        let differs = |fact: &&(bool, bool, bool)| is_known(fact) && fact.2;
        let differing = facts.iter().chain([&far_apart]).filter(differs);
        let keeps = |position: &Position| position.category() == Category::Goalkeeper;
        Comparison {
            known: facts.iter().filter(is_known).count() as u8,
            differing: differing.count() as u8,
            complete: facts.iter().all(|&(game, provider, _)| provider || !game),
            exact: facts.iter().all(|fact| is_known(&fact) && !fact.2)
                && gap == 0
                && self.height == person.height,
            age_differs: differs(&&age),
            country_differs: differs(&&country),
            other_kind: self
                .position
                .zip(person.positions.first())
                .is_some_and(|(own, usual)| keeps(own) != keeps(usual)),
            position_fits: self
                .position
                .filter(|_| !person.positions.is_empty())
                .map(|own| {
                    let mut played = person.positions.iter();
                    played.any(|played| position::compatible(played, own))
                }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(position: Option<&Position>) -> PlayerFacts<'_> {
        PlayerFacts {
            position,
            countries: &["CHI", "CHL"],
            height: 178,
            age: 24,
        }
    }

    #[test]
    fn counts_what_is_known_and_what_differs() {
        let one_ahead = AgeScale::measure([(25, 24); 11]);
        let counts = |country: &str, height: u32, age: u32| {
            let person = PersonFacts::new(&[], country, height, age);
            let result = player(None).compare(&person, one_ahead);
            (result.known, result.differing, result.complete)
        };
        assert_eq!(counts("CHI", 181, 26), (3, 0, true));
        assert_eq!(counts("CHL", 183, 25), (3, 1, true));
        assert_eq!(counts("ARG", 0, 27), (2, 2, false));
        // Ages far apart count twice.
        assert_eq!(counts("CHI", 181, 32), (3, 1, true));
        assert_eq!(counts("CHI", 181, 33), (3, 2, true));
        assert_eq!(counts("CHI", 181, 17), (3, 2, true));
        assert_eq!(counts("", 0, 0), (0, 0, false));
        let is_exact = |country: &str, height: u32, age: u32| {
            let person = PersonFacts::new(&[], country, height, age);
            player(None).compare(&person, one_ahead).exact
        };
        assert!(is_exact("CHL", 178, 25));
        for (country, height, age) in [
            ("ARG", 178, 25),
            ("CHI", 179, 25),
            ("CHI", 178, 24),
            ("CHI", 178, 26),
            ("CHI", 0, 25),
            ("", 178, 25),
        ] {
            assert!(!is_exact(country, height, age), "{country} {height} {age}");
        }
        let person = PersonFacts::new(&[], "CHI", 181, 26);
        let nothing_known = PlayerFacts::default().compare(&person, one_ahead);
        assert_eq!((nothing_known.known, nothing_known.complete), (0, true));
    }

    #[test]
    fn ages_are_compared_across_the_years_since_the_game_came_out() {
        let differs = |ages: AgeScale, age: u32| {
            let person = PersonFacts::new(&[], "", 0, age);
            player(None).compare(&person, ages).age_differs
        };
        // An old game: everybody is six years older by now.
        let mut known = vec![(30, 24); 30];
        known.extend([(23, 18), (30, 23), (0, 24), (18, 30), (40, 20)]);
        let old = AgeScale::measure(known);
        assert_eq!((old.in_game(30), old.today(24)), (24, 30));
        assert_eq!(
            (old.in_game(0), old.today(0)),
            (0, 0),
            "unknown stays unknown"
        );
        assert!(!differs(old, 30) && !differs(old, 31) && differs(old, 32));
        assert!(differs(old, 24));
        // Unknown ages tell nothing.
        for unknown in [(0, 24), (30, 0)] {
            let ages = [[(30, 24); 11], [unknown; 11], [unknown; 11]].concat();
            assert_eq!(AgeScale::measure(ages), old);
        }
        // Too few to tell: only an age far off counts.
        let unmeasured = AgeScale::measure([(30, 24); 10]);
        assert!(!differs(unmeasured, 28) && differs(unmeasured, 29));
    }

    #[test]
    fn a_keeper_is_no_outfield_player() {
        let compared = |own: &str, played: &[&str]| {
            let own = Position::parse(own);
            let played: Vec<String> = played.iter().map(|&label| label.to_owned()).collect();
            let person = PersonFacts::new(&played, "", 0, 0);
            let player = player(own.as_ref());
            let comparison = player.compare(&person, AgeScale::default());
            (comparison.other_kind, comparison.position_fits)
        };
        assert_eq!(compared("RWF", &["GK"]), (true, Some(false)));
        assert_eq!(compared("RWF", &["CB"]), (false, Some(false)));
        assert_eq!(compared("GK", &["CM"]), (true, Some(false)));
        assert_eq!(compared("GK", &["Keeper"]), (false, Some(true)));
        assert_eq!(compared("RWF", &["CB", "RM"]), (false, Some(true)));
        assert_eq!(compared("RWF", &["RM", "GK"]), (false, Some(true)));
        assert_eq!(compared("RWF", &[]), (false, None));
        assert_eq!(compared("RWF", &["Everywhere"]), (false, None));
        assert_eq!(compared("", &["GK"]), (false, None));
    }
}
