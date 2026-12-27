//! The match database of one validated save: player and club name matcher plus
//! the club and roster tables the planning stages need.

use std::collections::{BTreeMap, HashMap};

use fl_save::edit_file::EditFile;
use fl_save::model::{NativePlayers, Position};
use fl_save::native::TeamBinDatabase;

use crate::countries::fotmob_codes;
use crate::matcher::{NameMatcher, PlayerAttrs};
use crate::pes_names::real_name;

/// Everything name matching needs from one save.
pub struct MatchDatabase {
    /// Player and club matcher. Provider team aliases are not loaded yet.
    pub matcher: NameMatcher,
    /// Playable clubs by team id: the input of the club identity index.
    pub club_names: BTreeMap<u32, String>,
    /// Roster player ids of every team.
    pub rosters: HashMap<u32, Vec<u32>>,
    /// Display name of every catalog player (one per id, for roster evidence).
    pub player_names: HashMap<u32, String>,
}

/// Display names of the save's playable clubs.
///
/// Football Life saves abbreviate their own club names, so the game's
/// `Team.bin` supplies them (a club it lacks keeps the save's name). PES 2021
/// saves use the save's names, but for those the game made up.
pub fn save_club_names(edit: &EditFile, teams: Option<&TeamBinDatabase>) -> BTreeMap<u32, String> {
    let pes_2021 = edit.is_pes21();
    let clubs = edit.club_team_ids();
    edit.teams()
        .into_iter()
        .filter(|team| clubs.contains(&team.team_id))
        .map(|team| {
            let native = teams.and_then(|teams| teams.get(team.team_id));
            let name = if pes_2021 {
                let countries = native.map_or(&[][..], |record| fotmob_codes(record.country));
                real_name(&team.name, countries).map_or(team.name, str::to_owned)
            } else {
                native.map_or(team.name, |record| record.name.clone())
            };
            (team.team_id, name)
        })
        .collect()
}

/// FotMob's codes for the country of each of `clubs`, from the game's
/// `Team.bin`. Clubs of an unknown country are left out.
pub fn save_club_countries(
    clubs: &BTreeMap<u32, String>,
    teams: Option<&TeamBinDatabase>,
) -> HashMap<u32, &'static [&'static str]> {
    clubs
        .keys()
        .filter_map(|&id| Some((id, fotmob_codes(teams?.get(id)?.country))))
        .filter(|(_, codes)| !codes.is_empty())
        .collect()
}

/// Build the match database of `edit`, whose player catalog must be loaded
/// (with the native Player.bin attached before that).
///
/// `native` is the same Player.bin source attached to `edit`; it supplies the
/// ages of players the catalog does not merge.
/// `teams` is the game's Team.bin (see [`save_club_names`]).
pub fn build_match_database(
    edit: &EditFile,
    native: Option<&dyn NativePlayers>,
    teams: Option<&TeamBinDatabase>,
) -> MatchDatabase {
    let club_names = save_club_names(edit, teams);
    let rosters: HashMap<u32, Vec<u32>> = edit
        .rosters()
        .into_iter()
        .map(|team| (team.team_id, team.roster().collect()))
        .collect();

    let mut catalog: Vec<_> = edit
        .player_catalog()
        .map(|c| c.players.values().collect())
        .unwrap_or_default();
    catalog.sort_unstable_by_key(|player| player.player_id);
    let records: Vec<(String, u32)> = catalog
        .iter()
        .map(|p| (p.name.clone(), p.player_id))
        .collect();
    let player_names = catalog
        .iter()
        .map(|p| (p.player_id, p.name.clone()))
        .collect();

    // Age comes from Player.bin whenever it has the player, rostered or not.
    // The catalog only merges native metadata for rostered players, so a free
    // agent would read as "unknown age" (compatible with any provider age)
    // until a run registers him, and then turn incompatible: two namesakes
    // would trade places on every rerun. The registered position stays the
    // catalog's: provider position labels are loose, and widening that check
    // to every free agent would reject exact-name matches whose label differs.
    let label = |position: Option<Position>| {
        position
            .map(|position| position.name().to_owned())
            .unwrap_or_default()
    };
    let attrs: HashMap<u32, PlayerAttrs> = catalog
        .iter()
        .map(|p| {
            let record = native
                .and_then(|native| native.native_player(p.player_id))
                .unwrap_or_default();
            let attrs = PlayerAttrs {
                position: label(p.position),
                nationality: String::new(),
                age: if record.age != 0 { record.age } else { p.age },
                native_position: label(record.position),
                countries: fotmob_codes(record.nationality),
                height: record.height,
                other_name: record.name.to_owned(),
                shirt_name: if p.print_name.is_empty() {
                    record.print_name.to_owned()
                } else {
                    p.print_name.clone()
                },
            };
            (p.player_id, attrs)
        })
        .collect();

    let clubs = club_names.iter().map(|(&id, name)| (name.clone(), id));
    MatchDatabase {
        matcher: NameMatcher::new(records, attrs, clubs),
        club_names,
        rosters,
        player_names,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::base_save;
    use fl_save::layout;
    use fl_save::model::NativePlayer;
    use std::collections::HashSet;
    use std::sync::Arc;

    /// Player.bin double that lists one free agent.
    struct OneRecord {
        player_id: u32,
        age: u32,
    }

    impl NativePlayers for OneRecord {
        fn native_player(&self, player_id: u32) -> Option<NativePlayer<'_>> {
            (player_id == self.player_id).then_some(NativePlayer {
                player_id,
                name: "Free Agent",
                position: Some(Position::Gk),
                age: self.age,
                ..NativePlayer::default()
            })
        }

        fn native_ids(&self) -> Vec<u32> {
            vec![self.player_id]
        }
    }

    /// A save of three clubs, and its game's `Team.bin`.
    fn three_clubs(names: [&str; 3]) -> (EditFile, TeamBinDatabase) {
        const CLUBS: [(u32, u16); 3] = [(101, 204), (102, 204), (2001, 144)];
        let mut save = vec![0; layout::EXPECTED_DATA_SIZE];
        save[layout::HDR_TEAM_COUNT] = 3;
        let mut teams = Vec::new();
        for (slot, ((id, country), name)) in CLUBS.into_iter().zip(names).enumerate() {
            let entry = layout::TEAM_START + slot * layout::TEAM_ENTRY_SIZE;
            save[entry..entry + 4].copy_from_slice(&id.to_le_bytes());
            let at = entry + layout::TE_TEAM_NAME;
            save[at..at + name.len()].copy_from_slice(name.as_bytes());
            let league = layout::COMPETITION_ENTRY_START + slot * 4;
            save[league..league + 4].copy_from_slice(&id.to_le_bytes());

            let mut record = vec![0; 1532];
            record[0x08..0x0C].copy_from_slice(&id.to_le_bytes());
            record[0x46..0x48].copy_from_slice(&(country << 2).to_le_bytes());
            record[0x170..0x174].copy_from_slice(b"Game");
            teams.extend(record);
        }
        let teams = TeamBinDatabase::from_bytes(&teams).unwrap();
        (EditFile::from_bytes(save).unwrap(), teams)
    }

    #[test]
    fn a_pes_2021_save_has_its_clubs_real_names() {
        let (mut edit, teams) = three_clubs(["ARSENAL", "CHELSEA B", "ARSENAL"]);
        let names = |edit: &EditFile, teams| -> Vec<String> {
            save_club_names(edit, teams).into_values().collect()
        };
        assert_eq!(names(&edit, Some(&teams)), ["Game", "Game", "Game"]);
        edit.set_pes21(true);
        assert_eq!(
            names(&edit, Some(&teams)),
            ["ARSENAL", "Chelsea", "Arsenal de Sarandí"]
        );
        assert_eq!(names(&edit, None), ["ARSENAL", "Chelsea", "ARSENAL"]);
    }

    /// Each of several clubs of one name keeps it, but nobody knows which of
    /// them the name alone means.
    #[test]
    fn clubs_of_one_name_all_have_it() {
        let (edit, _) = three_clubs(["Nacional", "Rangers", "Nacional"]);
        let matcher = build_match_database(&edit, None, None).matcher;
        assert_eq!(matcher.team_name(101), Some("Nacional"));
        assert_eq!(matcher.team_name(2001), Some("Nacional"));
        assert_eq!(matcher.match_team("Rangers", None).id, Some(102));
        assert_eq!(matcher.match_team("Nacional", None).id, None);
    }

    /// Native Player.bin ages apply to every catalog player, not only the
    /// rostered ones. Otherwise a free agent reads as "unknown age" (compatible
    /// with any provider age) until a run signs him, and then turns
    /// incompatible: two namesakes would trade places on every rerun.
    #[test]
    fn native_age_and_position_apply_to_free_agents_too() {
        let Some(mut edit) = base_save() else { return };
        let rostered: HashSet<u32> = edit
            .rosters()
            .iter()
            .flat_map(|team| team.roster())
            .collect();
        let free_agent = rostered.iter().max().unwrap() + 1000;
        let native = Arc::new(OneRecord {
            player_id: free_agent,
            age: 22,
        });
        edit.attach_native(Some(native.clone()));
        let catalog = edit.load_player_catalog();
        assert_eq!(catalog.players[&free_agent].name, "Free Agent");
        assert_eq!(catalog.players[&free_agent].position, None);

        let without = build_match_database(&edit, None, None);
        assert!(
            without.matcher.is_player_age_compatible(free_agent, 40),
            "without native metadata the free agent's age is unknown"
        );

        let with = build_match_database(&edit, Some(&*native), None);
        assert!(with.matcher.is_player_age_compatible(free_agent, 24));
        assert!(!with.matcher.is_player_age_compatible(free_agent, 40));
        assert_eq!(
            with.matcher.player_position(free_agent),
            "",
            "the registered position stays the catalog's"
        );
    }
}
