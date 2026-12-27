//! What planning needs from the matcher, the club-identity index and the save.
//!
//! Narrow traits instead of the concrete types so planning compiles and tests
//! without a player catalog, and so every optional probe of a matcher has one
//! explicit, defaulted method.

use std::collections::HashSet;

use fl_save::roster::OverflowExplanation;

/// A club match: `id` is `None` when no save club matched; `confidence` is
/// meaningful either way.
#[derive(Debug, Clone, PartialEq)]
pub struct TeamHit {
    pub id: Option<u32>,
    pub name: String,
    pub confidence: f64,
}

impl TeamHit {
    pub fn none(confidence: f64) -> Self {
        Self {
            id: None,
            name: String::new(),
            confidence,
        }
    }
}

/// A player match, shaped like [`TeamHit`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerHit {
    pub id: Option<u32>,
    pub name: String,
    pub confidence: f64,
}

impl PlayerHit {
    pub fn none(confidence: f64) -> Self {
        Self {
            id: None,
            name: String::new(),
            confidence,
        }
    }
}

pub use crate::club_identity::NameResolution as Resolution;
pub use crate::matcher::PlayerQuery;
use crate::matcher::{KnownNames, PlayerFacts, Words};

/// Club-name matching against the save's playable clubs.
pub trait TeamMatcher {
    /// Best save club for `name`. `threshold: None` uses the matcher default.
    fn match_team(&self, name: &str, threshold: Option<f64>) -> TeamHit;

    /// Display name of a save club; empty when unknown.
    fn team_name(&self, team_id: u32) -> &str;
}

/// Player matching, and what the save knows of each player.
pub trait PlayerMatcher: TeamMatcher {
    fn match_player(&self, name: &str, query: &PlayerQuery<'_>) -> PlayerHit;

    fn is_player_metadata_compatible(&self, _player_id: u32, _position: &str, _age: u32) -> bool {
        true
    }

    /// `(folded, display)` names of a player.
    fn player_names(&self, _player_id: u32) -> &[(String, String)] {
        &[]
    }

    /// Everything the game calls a player, word by word.
    fn known_names(&self, _player_id: u32) -> Option<&KnownNames> {
        None
    }

    /// The players with this folded word in a full name.
    fn players_with_word(&self, _word: &str) -> &[u32] {
        &[]
    }

    /// The players with a full name of exactly these words, in any order.
    fn players_with_words(&self, _words: &Words) -> &[u32] {
        &[]
    }

    /// What the game knows of a player besides the names.
    fn player_facts(&self, _player_id: u32) -> PlayerFacts<'_> {
        PlayerFacts::default()
    }
}

/// Learned FotMob ↔ save club bindings plus save-name lookup.
pub trait ClubIdentity {
    fn pes_for_fotmob(&self, fotmob_id: i64) -> Option<u32>;
    fn fotmob_for_pes(&self, team_id: u32) -> Option<i64>;
    fn resolve_name(&self, name: &str) -> Resolution;
    /// `(fotmob_id, save team id)` bindings.
    fn bindings(&self) -> Vec<(i64, u32)>;

    /// The two are known to be different clubs.
    fn is_denied(&self, _fotmob_id: i64, _team_id: u32) -> bool {
        false
    }

    /// A FotMob club that is certainly none of the save's, though its `name`
    /// resembles one of theirs.
    fn is_outside(&self, _fotmob_id: i64, _name: &str) -> bool {
        false
    }

    /// Whether a source may mean the save club by `name`, which it may know by
    /// FotMob id too.
    fn may_be(&self, _name: &str, _fotmob_id: Option<i64>, _team_id: u32) -> bool {
        true
    }

    /// Too many clubs have this word in their names to tell one from another.
    fn is_common_word(&self, _word: &str) -> bool {
        false
    }

    /// The save club a source means by `name`, which it may know by FotMob id
    /// too. A name that leads to a save club known to be another FotMob club
    /// is a different club of that name (`Rangers` in Chile).
    fn resolve_club(&self, name: &str, fotmob_id: Option<i64>) -> Resolution {
        let fotmob_id = fotmob_id.filter(|&id| id > 0);
        if let Some(team) = fotmob_id.and_then(|id| self.pes_for_fotmob(id)) {
            return Resolution::Team(team);
        }
        let verdict = self.resolve_name(name);
        let Some(id) = fotmob_id else {
            return verdict;
        };
        let is_unsure = match verdict {
            Resolution::Team(team) => {
                self.is_denied(id, team)
                    || self.fotmob_for_pes(team).is_some_and(|bound| bound != id)
            }
            Resolution::Unresolved => true,
            Resolution::Outside => false,
        };
        match is_unsure {
            true if self.is_outside(id, name) => Resolution::Outside,
            true => Resolution::Unresolved,
            false => verdict,
        }
    }
}

/// Chooses the player a full club releases for an incoming signing.
pub trait OverflowSelector {
    /// Best release candidate at `team_id` for `incoming`, given a virtual
    /// 40-slot roster (0 = empty) and extra protected players.
    fn find_candidate(
        &self,
        team_id: u32,
        incoming: u32,
        roster: &[u32],
        protected: &HashSet<u32>,
    ) -> Option<u32>;

    /// Why `player_id` is the candidate; `None` when it is not.
    fn describe(
        &self,
        _team_id: u32,
        _player_id: u32,
        _roster: &[u32],
        _protected: &HashSet<u32>,
    ) -> Option<OverflowExplanation> {
        None
    }
}

/// Read access to the current shirt numbers of a club.
pub trait RosterReader {
    /// `(player ids, shirt numbers)` per slot (0 = empty), `None` for an
    /// unknown team.
    fn roster(&self, team_id: u32) -> Option<(Vec<u32>, Vec<u32>)>;
}
