//! Which save club a source means by a name and a FotMob id.

use std::collections::HashSet;

use super::support::identity;
use crate::planning::ports::Resolution;
use crate::planning::{SaveClubs, Side};

/// FotMob's Liverpool Montevideo (2219) is not the save's Liverpool, and
/// neither is any other club that FotMob knows under another id.
#[test]
fn a_name_with_another_fotmob_id_is_another_club() {
    let mut clubs = identity(&[(8650, 103)], None);
    let club_ids = HashSet::from([103, 104]);
    for (name, team) in [("Liverpool", 103), ("Everton", 104)] {
        clubs.names.insert(name.to_owned(), Resolution::Team(team));
    }
    clubs.denied = vec![(8669, 104)];
    let saves = SaveClubs {
        identity: &clubs,
        club_ids: &club_ids,
    };
    let side = |name: &str, id: Option<i64>| saves.save_club(&[name], id);
    assert_eq!(side("Liverpool", Some(8650)), Side::Team(103));
    assert_eq!(side("Liverpool", None), Side::Team(103));
    assert_eq!(side("Liverpool", Some(2219)), Side::Unresolved);
    // Not bound to any id: the name decides, unless that id is ruled out.
    assert_eq!(side("Everton", Some(8668)), Side::Team(104));
    assert_eq!(side("Everton", Some(8669)), Side::Unresolved);
}
