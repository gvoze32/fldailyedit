//! Who the members of the live squads are. Every pair of names is one an
//! update came across.

use std::collections::{BTreeMap, HashMap, HashSet};

use fl_sources::model::{SquadMember, SquadSnapshot, Transfer};

use super::support::*;
use crate::matcher::PlayerAttrs;
use crate::planning::{Reports, ShirtNumbers, SquadIdentities, SquadInput, identify_squads};

const CLUBS: [(&str, u32); 3] = [("Club One", 1), ("Club Two", 2), ("Club Three", 3)];

/// Years the game is behind today.
const YEARS_BEHIND: u32 = 1;

/// The save clubs 1, 2 and 3 (FotMob ids 901, 902 and 903). The first eleven
/// players of club 1 are certain, and tell how old the game is.
struct World {
    /// Added to the ids of players. The lowest ones belong to legends.
    first_id: u32,
    names: Vec<(String, u32)>,
    attrs: HashMap<u32, PlayerAttrs>,
    rosters: HashMap<u32, Vec<u32>>,
    numbers: ShirtNumbers,
    squads: BTreeMap<u32, Vec<SquadMember>>,
    news: Vec<Transfer>,
    /// What the transfer log takes FotMob ids for.
    logged: HashMap<i64, u32>,
    threshold: f64,
}

/// `BRA 183 26 CDM,CM #5`: country, height, age, positions and shirt number,
/// each of which may be missing.
#[derive(Default)]
struct Facts {
    country: String,
    height: u32,
    age: u32,
    positions: Vec<String>,
    number: Option<u32>,
}

fn facts(text: &str) -> Facts {
    let mut facts = Facts::default();
    for (at, part) in text.split_whitespace().enumerate() {
        match part.strip_prefix('#').unwrap_or(part).parse::<u32>() {
            Ok(number) if part.starts_with('#') => facts.number = Some(number),
            Ok(number) if number >= 100 => facts.height = number,
            Ok(number) => facts.age = number,
            Err(_) if at == 0 && part.len() == 3 => part.clone_into(&mut facts.country),
            Err(_) => facts.positions = part.split(',').map(str::to_owned).collect(),
        }
    }
    facts
}

impl World {
    fn new() -> Self {
        let mut world = Self {
            first_id: 100_000,
            names: Vec::new(),
            attrs: HashMap::new(),
            rosters: (1..=3).map(|club| (club, Vec::new())).collect(),
            numbers: ShirtNumbers::new(),
            squads: (1..=3).map(|club| (club, Vec::new())).collect(),
            news: Vec::new(),
            logged: HashMap::new(),
            threshold: 80.0,
        };
        for at in 0..11 {
            let name = format!("Regular Number{at}");
            let game_age = 20 + at;
            let today = game_age + YEARS_BEHIND;
            world.player(100 + at, &name, "", &format!("ESP 180 {game_age} CMF"), 1);
            world.member(
                100 + i64::from(at),
                &name,
                &format!("ESP 180 {today} CM"),
                1,
            );
            for club in 2..=3 {
                let id = i64::from(club) * 1000 + i64::from(at);
                world.member(id, &format!("Someone Else{id}"), "", club);
            }
        }
        world
    }

    /// A player of the game, at a club or (0) at none.
    fn player(&mut self, id: u32, name: &str, shirt_name: &str, known: &str, club: u32) {
        let id = self.first_id + id;
        let known = facts(known);
        let country: &'static str = known.country.leak();
        self.names.push((name.to_owned(), id));
        self.attrs.insert(
            id,
            PlayerAttrs {
                position: known.positions.first().cloned().unwrap_or_default(),
                age: known.age,
                countries: if country.is_empty() {
                    &[]
                } else {
                    vec![country].leak()
                },
                height: known.height,
                shirt_name: shirt_name.to_owned(),
                ..PlayerAttrs::default()
            },
        );
        if club > 0 {
            self.rosters.get_mut(&club).unwrap().push(id);
            if let Some(number) = known.number {
                self.numbers.entry(club).or_default().insert(id, number);
            }
        }
    }

    /// So many more players of the game with this word in their names.
    fn others_called(&mut self, word: &str, count: u32) {
        for _ in 0..count {
            let id = 1000 + self.names.len() as u32;
            self.player(id, &format!("{word} Number{id}"), "", "BRA 195 40 GK", 0);
        }
    }

    /// Somebody in the live squad of a club.
    fn member(&mut self, id: i64, name: &str, known: &str, club: u32) {
        let known = facts(known);
        self.squads.get_mut(&club).unwrap().push(SquadMember {
            player_name: name.to_owned(),
            player_id_fotmob: Some(id),
            position: known.positions.first().cloned().unwrap_or_default(),
            positions: known.positions,
            country: known.country,
            height: known.height,
            age: known.age,
            shirt_number: known.number,
            ..SquadMember::default()
        });
    }

    /// A transfer FotMob reports, between clubs of the save.
    fn moved(&mut self, id: i64, from: u32, to: u32) {
        self.news.push(Transfer {
            player_id_fotmob: Some(id),
            from_club_id_fotmob: Some(900 + i64::from(from)),
            to_club_id_fotmob: Some(900 + i64::from(to)),
            ..Transfer::default()
        });
    }

    /// A transfer another source reports, which knows people by name only.
    fn reported(&mut self, name: &str, from: u32, to: u32) {
        let club = |id: u32| CLUBS[id as usize - 1].0;
        self.news.push(Transfer {
            sources: vec!["wikipedia".to_owned()],
            ..transfer(name, club(from), club(to))
        });
    }

    fn identify(&self) -> SquadIdentities {
        let matcher = matcher_owned(&self.names, self.attrs.clone(), &CLUBS);
        let club_identity = identity(&[(901, 1), (902, 2), (903, 3)], Some(&matcher));
        let snapshots: Vec<SquadSnapshot> = self
            .squads
            .iter()
            .map(|(&club, members)| {
                snapshot(
                    CLUBS[club as usize - 1].0,
                    900 + i64::from(club),
                    members.clone(),
                )
            })
            .collect();
        let reports = Reports::new(&matcher, Some(&club_identity), &self.news);
        identify_squads(&SquadInput {
            matcher: &matcher,
            threshold: self.threshold,
            snapshots: &snapshots,
            club_identity: Some(&club_identity),
            club_ids: &HashSet::from([1, 2, 3]),
            rosters: &self.rosters,
            shirt_numbers: Some(&self.numbers),
            reports: &reports,
            logged: &self.logged,
        })
    }

    fn find(&self, member: i64) -> Option<u32> {
        let found = self.identify().fotmob_to_pes.get(&member).copied();
        found.map(|id| id - self.first_id)
    }
}

/// One player and one member of club 1.
fn at_one_club(player: (&str, &str, &str), member: (&str, &str)) -> bool {
    let mut world = World::new();
    let (name, shirt_name, known) = player;
    world.player(7, name, shirt_name, known, 1);
    world.member(70, member.0, member.1, 1);
    world.find(70).is_some()
}

/// One player without a club and one member of club 2.
fn elsewhere(player: (&str, &str), member: (&str, &str)) -> bool {
    let mut world = World::new();
    world.player(7, player.0, "", player.1, 0);
    world.member(70, member.0, member.1, 2);
    world.find(70).is_some()
}

#[test]
fn at_the_own_club_a_full_name_is_enough() {
    assert!(at_one_club(
        ("Béni Nkololo", "NKOLOLO", "COD 172 25 CF"),
        ("Béni Nkololo", "FRA 178 30 RM"),
    ));
    // Asian names come in either order.
    assert!(at_one_club(
        ("Li Hao", "LI HAO", "CHN 192 20 GK"),
        ("Hao Li", ""),
    ));
    // A goalkeeper is nobody else, unless FotMob is wrong about that.
    assert!(!at_one_club(
        ("Juan Ramírez", "J. RAMÍREZ", "COL 182 27 AMF"),
        ("Juan Ramírez", "COL 185 29 GK"),
    ));
    let keeper = ("Damián Fernández", "FERNANDEZ", "ARG 187 22 GK #38");
    assert!(at_one_club(
        keeper,
        ("Damián Fernández", "ARG 188 23 LW #38")
    ));
    for member in ["ARG 188 23 LW #8", "URU 188 23 LW #38"] {
        assert!(!at_one_club(keeper, ("Damián Fernández", member)));
    }
}

#[test]
fn at_the_own_club_other_spellings_need_facts() {
    let player = ("Kim Jin-Kyu", "J. K. KIM", "KOR 177 28 CMF");
    assert!(at_one_club(player, ("Kim Jin-Gyu", "KOR 177 29 CM")));
    assert!(!at_one_club(player, ("Kim Jin-Gyu", "KOR 190 24 CM")));
    assert!(!at_one_club(player, ("Kim Jin-Gyu", "")));
    // One fact may differ if he wears the number, or a word is the same.
    let numbered = ("Kim Jin-Kyu", "J. K. KIM", "KOR 177 28 CMF #5");
    assert!(!at_one_club(numbered, ("Kim Jin-Gyu", "KOR 190 29 CM #6")));
    assert!(at_one_club(numbered, ("Kim Jin-Gyu", "KOR 190 29 CM #5")));
    assert!(!at_one_club(numbered, ("Kim Jin-Gyu", "KOR 190 24 CM #5")));
    assert!(at_one_club(
        ("Marcus Pedersen", "PEDERSEN", "NOR 176 25 RB"),
        ("Marcus Holmgren Pedersen", "NOR 183 26 RB,RM"),
    ));
    // Without the height, he has to play there or wear the number.
    let player = ("Josh Duffus", "DUFFUS", "ENG 180 21 CF #17");
    assert!(at_one_club(player, ("Joshua Duffus", "ENG 22 ST #9")));
    assert!(!at_one_club(player, ("Joshua Duffus", "ENG 22 LB #9")));
    assert!(at_one_club(player, ("Joshua Duffus", "ENG 22 LB #17")));
    // The same words in the names of two people.
    let mut world = World::new();
    world.player(7, "Harry Wilson", "WILSON", "WAL 173 28 RWF", 1);
    world.player(8, "Ben Wilson", "", "", 0);
    world.player(9, "Kane Wilson", "", "", 0);
    world.member(70, "Wilson Harris", "WAL 173 29 RW", 1);
    assert_eq!(world.find(70), None);
}

#[test]
fn a_part_of_the_name_needs_the_shirt_number_too() {
    let player = ("Valentin Castellanos", "CASTELLANOS", "ARG 179 27 CF #11");
    assert!(at_one_club(
        player,
        ("Taty Castellanos", "ARG 178 28 ST #11")
    ));
    // The family name and everything else.
    assert!(at_one_club(
        player,
        ("Taty Castellanos", "ARG 178 28 ST #9")
    ));
    // A relative.
    assert!(!at_one_club(
        player,
        ("Taty Castellanos", "ARG 178 24 ST #9")
    ));
    assert!(!at_one_club(
        player,
        ("Taty Castellanos", "ARG 178 28 CB #9")
    ));
    // The number alone does not do it, nor does it for another age.
    assert!(!at_one_club(player, ("Taty Castellanos", "ARG ST #11")));
    assert!(at_one_club(
        ("Kevin Retamar", "N. RETAMAR", "ARG 175 26 RWF #43"),
        ("Nicolás Retamar", "ARG 27 CAM,RW #43"),
    ));
    assert!(!at_one_club(
        ("Edson Lucas", "LUCAS", "BRA 174 25 CMF #5"),
        ("Zé Lucas", "BRA 174 18 CDM,CM #5"),
    ));
    assert!(!at_one_club(
        ("Miguel Bañuz", "BANUZ", "ESP 186 32 GK #1"),
        ("Miguel Parera", "ESP 186 30 GK #1"),
    ));
}

#[test]
fn a_family_name_needs_every_fact_and_no_namesake() {
    // But he may have two countries.
    let player = ("Jaurès Assoumou", "ASSOUMOU", "FRA 182 23 LWF #47");
    assert!(at_one_club(
        player,
        ("Kouadou Assoumou", "CIV 182 24 LW,LM #15")
    ));
    for member in ["CIV 182 24 CB #15", "FRA 190 24 LW #15", "CIV 24 LW #15"] {
        assert!(!at_one_club(player, ("Kouadou Assoumou", member)));
    }

    let mut world = World::new();
    world.player(7, "Fernando Quintero", "QUINTERO", "COL 167 32 AMF", 1);
    world.member(70, "Juan Quintero", "COL 167 33 CAM,ST", 1);
    // Quintero is no rare word.
    world.player(8, "Carlos Quintero", "", "COL 180 30 CB", 2);
    world.player(9, "Mario Quintero", "", "COL 180 30 CB", 3);
    assert_eq!(world.find(70), Some(7));
    // These share a name with one of the two, but little else.
    world.player(10, "Juan Quintero", "", "COL 185 22 CB", 0);
    world.member(71, "Fernando Quintero", "ESP 190 20 CB", 2);
    assert_eq!(world.find(70), Some(7));
    // This one may be the player of the club.
    world.member(72, "Fernando Quintero", "COL 167 33 CAM", 3);
    assert_eq!((world.find(70), world.find(72)), (None, Some(7)));
}

#[test]
fn a_rare_word_needs_every_fact() {
    let player = ("Rwan Seco", "RWAN", "BRA 187 23 CF #8");
    assert!(at_one_club(player, ("Rwan Cruz", "BRA 187 24 ST,LW #12")));
    assert!(!at_one_club(player, ("Rwan Cruz", "BRA 24 ST,LW #12")));
    assert!(!at_one_club(player, ("Rwan Cruz", "BRA 187 24 CB #12")));
    assert!(!at_one_club(player, ("Rwan Cruz", "BRA 187 19 ST,LW #12")));

    let mut world = World::new();
    world.player(7, "Gabriel Braga", "BRAGA", "BRA 187 23 CF", 1);
    world.member(70, "Gabriel Cruz", "BRA 187 24 ST", 1);
    world.player(8, "Gabriel Moura", "MOURA", "ARG 170 30 CB", 2);
    assert_eq!(world.find(70), Some(7), "one of two");
    world.player(9, "Gabriel Prado", "PRADO", "ARG 170 30 CB", 3);
    assert_eq!(world.find(70), None, "one of three");
}

#[test]
fn whoever_wears_the_number_is_not_a_namesake_without_a_club() {
    let mut world = World::new();
    world.player(7, "Mateus Cocão", "MATEUS", "BRA 174 23 CMF #85", 1);
    world.member(70, "Mateus Carvalho", "BRA 174 24 CM #85", 1);
    world.player(8, "Mateus Carvalho", "MATEUS", "BRA 178 22 DMF", 0);
    assert_eq!(world.find(70), Some(7));
    world.rosters.get_mut(&2).unwrap().push(100_008);
    assert_eq!(world.find(70), Some(8), "he has come from there");
}

#[test]
fn a_similar_name_and_the_number_give_way_to_the_very_name() {
    let mut world = World::new();
    world.player(7, "Claudio Fernández", "FERNÁNDEZ", "CHI 175 25 RB #7", 1);
    world.member(70, "Fernando Romero", "PAR 175 26 ST #7", 1);
    assert_eq!(world.find(70), Some(7), "nobody else is like him");
    world.player(8, "Fernando Romero", "ROMERO", "PAR 174 23 CF", 0);
    assert_eq!(world.find(70), Some(8));
}

#[test]
fn a_single_word_needs_the_facts() {
    let player = ("Everton Pereira", "EVERTON", "FRA 184 18 DMF");
    assert!(at_one_club(player, ("Everton", "FRA 183 19 CB")));
    // Providers often lack the height. Then the position must fit.
    assert!(at_one_club(player, ("Everton", "FRA 19 CDM")));
    assert!(!at_one_club(player, ("Everton", "FRA 19 ST")));
    assert!(!at_one_club(player, ("Everton", "FRA 19")));
    assert!(!at_one_club(player, ("Everton", "FRA 23 CDM")));
    assert!(!at_one_club(player, ("Everton", "CDM")));
    // If that is what he is called, one of them may differ.
    let mut world = World::new();
    world.player(7, "Vitinho", "VITINHO", "BRA 175 32 LWF #29", 1);
    world.others_called("Vitinho", 3);
    world.member(70, "Vitinho", "BRA 180 28 LW #30", 1);
    assert_eq!(world.find(70), None);
    world.member(71, "Vitinho", "BRA 180 33 LW,CAM #11", 1);
    assert_eq!((world.find(70), world.find(71)), (None, Some(7)));
    // The number helps no more than that.
    let player = ("Mário Camora", "CAMORA", "POR 178 39 LB #45");
    assert!(at_one_club(player, ("Camora", "ROU 179 40 LB #45")));
    assert!(!at_one_club(player, ("Camora", "ROU 170 40 LB #45")));
}

#[test]
fn a_single_word_gives_way_to_the_whole_name() {
    let mut world = World::new();
    world.player(7, "Wallace", "WALLACE", "BRA 180 24 CB", 1);
    world.member(70, "Wallace Fortuna", "BRA 181 25 CB", 1);
    world.player(8, "Wallace Fortuna", "", "BRA 190 24 CB", 0);
    assert_eq!(world.find(70), Some(7), "the other one is taller");
    world.player(9, "Wallace Fortuna", "", "BRA 181 24 CB", 0);
    assert_eq!(world.find(70), Some(9));
}

#[test]
fn the_same_word_beats_a_similar_one() {
    let mut world = World::new();
    world.player(7, "Romildo Del Piage", "ROMILDO", "BRA 180 24 DMF", 1);
    world.member(70, "Rildo", "BRA 178 26 LW", 1);
    assert_eq!(world.find(70), None, "only similar, and he plays elsewhere");
    world.member(71, "Del Piage", "BRA 183 26 CDM", 1);
    // Similar enough on its own.
    world.member(72, "Romilda", "BRA 180 25 CDM", 1);
    assert_eq!((world.find(71), world.find(72)), (Some(7), None));
}

#[test]
fn nobody_is_two_people() {
    let mut world = World::new();
    world.player(7, "Kevin Palacios", "", "COL 173 24 LWF", 1);
    world.member(70, "Kevin Palacios", "COL 173 25 LW", 1);
    world.member(71, "Kevin Palacios", "COL 173 25 LW", 1);
    let found = world.identify();
    assert_eq!(found.pes_to_fotmob.len(), 11, "either may be him");
    assert!(found.listed.contains(&70) && found.listed.contains(&71));
}

#[test]
fn a_namesake_who_joins_the_club_is_not_the_player_who_left() {
    let mut world = World::new();
    world.player(7, "Iván Ramírez", "I. RAMIREZ", "PAR 175 30 RB", 1);
    world.member(70, "Ivan Ramírez", "PAR 176 22 LW", 1);
    assert_eq!(world.find(70), Some(7), "as far as the squads tell");
    world.member(71, "Iván Ramírez", "PAR 177 31 RB,RWB", 2);
    world.moved(71, 1, 2);
    assert_eq!((world.find(70), world.find(71)), (None, Some(7)));
}

/// Nacional of Montevideo and LDU Quito both have a Lucas Rodríguez, and the
/// save still has the one of Quito at Nacional.
#[test]
fn a_namesake_at_the_club_is_not_the_player_whom_every_fact_fits_elsewhere() {
    let mut world = World::new();
    world.player(7, "Lucas Rodríguez", "L. RODRIGUEZ", "ARG 169 27 RMF #9", 1);
    world.member(70, "Lucas Rodríguez", "URU 168 33 CDM,CM #9", 1);
    assert_eq!(world.find(70), Some(7), "as far as the squads tell");
    world.member(71, "Lucas Rodríguez", "ARG 170 28 CAM,ST", 2);
    assert_eq!((world.find(70), world.find(71)), (None, Some(7)));

    // With a doubt about the other, or hardly any about this one, he stays.
    for (here, there) in [
        ("URU 168 33 CM", "ARG 28 CAM"),
        ("URU 168 33 CM", "ARG 180 28 CAM"),
        ("URU 168 28 CM", "ARG 170 28 CAM"),
    ] {
        let mut world = World::new();
        world.player(7, "Lucas Rodríguez", "", "ARG 169 27 RMF", 1);
        world.member(70, "Lucas Rodríguez", here, 1);
        world.member(71, "Lucas Rodríguez", there, 2);
        assert_eq!(
            (world.find(70), world.find(71)),
            (Some(7), None),
            "{here}, {there}"
        );
    }
}

#[test]
fn a_player_may_be_at_any_club_the_news_name() {
    let mut world = World::new();
    world.player(7, "Thalisson Gabriel", "THALISSON", "BRA 190 22 CB", 3);
    world.member(70, "Thalisson", "BRA 24 CB", 2);
    assert_eq!(world.find(70), None);
    // On loan at 3 when the save was made, then sold by 1 to 2.
    world.moved(70, 1, 3);
    world.moved(70, 1, 2);
    assert_eq!(world.find(70), Some(7));

    // There, the news counts as much as his number.
    let mut world = World::new();
    world.player(7, "Matías Nahuel", "NAHUEL", "ESP 172 29 LWF", 3);
    world.member(70, "Nahuel Leiva", "ESP 172 30 LW", 2);
    world.player(8, "Nahuel Molina", "", "ARG 175 27 RB", 0);
    world.player(9, "Nahuel Guzmán", "", "ARG 192 39 GK", 0);
    assert_eq!(world.find(70), None);
    world.moved(70, 3, 2);
    assert_eq!(world.find(70), Some(7));
}

/// Then the number says nothing, and everything else must fit.
#[test]
fn at_a_club_from_the_news_a_part_of_the_name_needs_every_fact() {
    let finds = |player: (&str, &str), member: (&str, &str)| {
        let mut world = World::new();
        world.player(7, player.0, "", player.1, 3);
        world.member(70, member.0, member.1, 2);
        world.moved(70, 3, 2);
        // No word is a rare one.
        for word in player.0.split_whitespace() {
            world.others_called(word, 2);
        }
        world.find(70).is_some()
    };
    let nahuel = ("Matías Nahuel", "ESP 172 29 LWF");
    assert!(finds(nahuel, ("Nahuel Leiva", "ESP 172 30 LW")));
    for (player, member) in [
        (nahuel, ("Nahuel Leiva", "ESP 172 30 CB")),
        (nahuel, ("Nahuel Leiva", "ESP 180 30 LW")),
        (nahuel, ("Nahuel Leiva", "ESP 30 LW")),
        (
            ("Rodrigo Dourado", "BRA 186 31 DMF"),
            ("Rodrigo Aguirre", "URU 182 32 ST"),
        ),
        (
            ("Abdullah Zaid", "KSA 170 21 CMF"),
            ("Abdullah Radif", "KSA 186 22 ST"),
        ),
        (
            ("Matteo Venturini", "ITA 182 20 CMF"),
            ("Matteo Motta", "ITA 182 21 LB"),
        ),
        // The family name does not help either.
        (
            ("Paulo Victor", "BRA 180 23 LB"),
            ("Marcos Victor", "BRA 185 24 RB,CB"),
        ),
        (
            ("Henrick Do Marcolino", "GAB 178 19 CF"),
            ("Jonathan Do Marcolino", "GAB 186 20 CB"),
        ),
    ] {
        assert!(!finds(player, member), "{} / {}", player.0, member.0);
    }
}

#[test]
fn a_report_names_the_old_club_without_knowing_the_id() {
    for (player, known, member, listed) in [
        // Too much differs to know by the name alone.
        (
            "Jérémy Sebas",
            "FRA 176 22 RWF",
            "Jérémy Sebas",
            "MTQ 187 23 ST",
        ),
        (
            "Herba Guirassy",
            "FRA 186 19 LWF",
            "Bahereba Guirassy",
            "FRA 186 20 LW",
        ),
    ] {
        let mut world = World::new();
        world.player(7, player, "", known, 3);
        world.member(70, member, listed, 2);
        assert_eq!(world.find(70), None, "{member}");
        world.reported("Somebody Else", 3, 2);
        assert_eq!(world.find(70), None, "{member}");
        world.reported(player, 3, 2);
        assert_eq!(world.find(70), Some(7), "{member}");
    }
    // Brothers: the report is about the one the squad does not have.
    let mut world = World::new();
    world.player(7, "Herba Guirassy", "", "FRA 186 19 LWF", 3);
    world.member(70, "Serhou Guirassy", "GUI 187 30 ST", 2);
    world.reported("Herba Guirassy", 3, 2);
    assert_eq!(world.find(70), None);
}

#[test]
fn elsewhere_a_full_name_needs_facts() {
    let player = ("Feng Boxuan", "CHN 181 28 LB");
    assert!(elsewhere(player, ("Boxuan Feng", "CHN 181 29 LB")));
    assert!(elsewhere(player, ("Feng Boxuan", "CHN 188 29")));
    assert!(!elsewhere(player, ("Feng Boxuan", "CHN 188 35 LB")));
    // In another order a fact may differ if the position fits.
    assert!(elsewhere(player, ("Boxuan Feng", "CHN 188 29 LB")));
    assert!(!elsewhere(player, ("Boxuan Feng", "CHN 188 29")));
    // Many have a second country.
    let player = ("Dan Sinaté", "MLI 181 19 LB");
    assert!(elsewhere(player, ("Dan Sinaté", "FRA 20 CB")));
    assert!(!elsewhere(player, ("Dan Sinaté", "FRA 24 CB")));
    assert!(!elsewhere(player, ("Dan Sinaté", "FRA 20 ST")));
}

#[test]
fn a_full_name_that_only_one_player_has_tells_more() {
    for (country, positions) in [("SCO", "ST"), ("IRL", "CB")] {
        let mut world = World::new();
        world.player(7, "Cole Burke", "", "SCO 180 17 CB", 0);
        world.member(70, "Cole Burke", &format!("{country} 18 {positions}"), 2);
        assert_eq!(world.find(70), Some(7), "{country} {positions}");
        // Another one, even if he is nothing like that.
        world.player(8, "Cole Burke", "", "USA 170 35 CMF", 0);
        assert_eq!(world.find(70), None, "{country} {positions}");
    }
}

#[test]
fn elsewhere_a_single_word_needs_every_fact_or_a_club() {
    // How many others have the word, the player's club and the member.
    let finds = |others: u32, club: u32, member: &str| {
        let mut world = World::new();
        world.player(7, "Weverton", "", "BRA 180 22 CF", club);
        world.others_called("Weverton", others);
        world.member(70, "Weverton", member, 2);
        world.find(70).is_some()
    };
    assert!(finds(1, 0, "BRA 180 23 ST"));
    assert!(!finds(1, 0, "BRA 184 23 CB"), "he plays elsewhere");
    assert!(!finds(1, 0, "BRA 185 23 ST"), "he is taller");
    assert!(!finds(1, 0, "BRA 23 ST"));
    assert!(!finds(1, 0, "23 ST"));
    assert!(finds(1, 3, "23 ST"), "he plays at a club of the save");
    assert!(!finds(1, 3, "BRA 23 ST"));
    // Nobody else in the game has the word.
    assert!(finds(0, 0, "BRA 184 23 CB"));
    assert!(finds(0, 0, "BRA 185 23 ST"));
    assert!(finds(0, 0, "BRA 23 ST"));
    assert!(!finds(0, 0, "BRA 23 CB"));
    assert!(!finds(0, 0, "BRA 185 23 CB"));
    assert!(!finds(0, 0, "BRA 180 30 ST"));
}

#[test]
fn elsewhere_the_more_speaks_against_him_the_rarer_the_name_must_be() {
    // How many others have each of the two words.
    let finds = |others: u32, member: &str| {
        let mut world = World::new();
        world.player(7, "Carlos Eduardo", "", "BRA 183 24 CMF", 0);
        world.others_called("Carlos", others);
        world.others_called("Eduardo", others);
        world.member(70, "Carlos Eduardo", member, 2);
        world.find(70).is_some()
    };
    let (agrees, elsewhere) = ("BRA 183 25 CM", "BRA 183 25 CB");
    let (taller, taller_elsewhere) = ("BRA 192 25 CM", "BRA 192 25 CB");
    for (others, found) in [
        (60, [true, false, false, false]),
        (30, [true, true, true, false]),
        (5, [true, true, true, true]),
    ] {
        let members = [agrees, elsewhere, taller, taller_elsewhere];
        assert_eq!(members.map(|member| finds(others, member)), found);
    }
    assert!(!finds(5, "ARG 192 25 CM"), "too much for any name");
}

#[test]
fn nobody_is_ten_years_older_than_himself() {
    assert!(!elsewhere(
        ("Gabriel Dias", "BRA 180 30 CMF"),
        ("Gabriel Dias", "BRA 180 18 CM"),
    ));
    assert!(!at_one_club(
        ("Yago Felipe", "YAGO", "BRA 174 30 CMF #14"),
        ("Felipe", "BRA 18 CM #14"),
    ));
    // Of these two the age decides.
    let mut world = World::new();
    world.player(7, "Tiago Parente", "", "POR 181 19 LB", 1);
    world.player(8, "Tiago Parente", "", "POR 181 21 LB", 0);
    world.member(70, "Tiago Parente", "POR 176 20 CB", 1);
    world.member(71, "Tiago Parente", "POR 180 22 LB,LM", 2);
    world.moved(71, 1, 2);
    assert_eq!((world.find(70), world.find(71)), (Some(7), Some(8)));
}

#[test]
fn a_legend_is_nobody_who_plays_today() {
    let finds = |first_id: u32, age: &str| {
        let mut world = World::new();
        world.first_id = first_id;
        world.player(837, "Rui Costa", "", "POR 180 30 AMF", 0);
        world.member(70, "Rui Costa", &format!("POR 179 {age} CAM"), 2);
        world.find(70)
    };
    assert_eq!(finds(0, "30"), None);
    assert_eq!(finds(100_000, "30"), Some(837));
    // He may have been in the game back then.
    let mut world = World::new();
    world.first_id = 0;
    world.player(4522, "Cristiano Ronaldo", "", "POR 187 40 CF", 0);
    world.member(70, "Cristiano Ronaldo", "POR 187 41 ST", 2);
    assert_eq!(world.find(70), Some(4522));
}

#[test]
fn of_two_players_with_the_name_the_better_match_is_taken() {
    let mut world = World::new();
    world.player(7, "Danilo Santos", "", "BRA 184 34 RB", 0);
    world.player(8, "Danilo Santos", "", "BRA 177 24 DMF", 0);
    world.member(70, "Danilo Santos", "BRA 184 35 CB,RB", 2);
    world.member(71, "Danilo Santos", "BRA 25 CM", 3);
    assert_eq!((world.find(70), world.find(71)), (Some(7), Some(8)));
    world.player(9, "Danilo Santos", "", "BRA 184 34 CB", 0);
    assert_eq!(world.find(70), None, "two fit equally well");
    // The other one is somebody else, wherever this one plays.
    let mut world = World::new();
    world.player(7, "Danilo Santos", "", "BRA 184 34 RB", 0);
    world.player(8, "Danilo Santos", "", "ARG 177 24 DMF", 0);
    world.member(70, "Danilo Santos", "BRA 184 35 ST", 2);
    assert_eq!(world.find(70), Some(7));

    // Either may be both, but one fits each better.
    let mut world = World::new();
    world.player(7, "Tiago Parente", "", "POR 180 21 LB", 0);
    world.player(8, "Tiago Parente", "", "POR 176 19 CB", 0);
    world.member(70, "Tiago Parente", "POR 180 22 LB,LM", 2);
    world.member(71, "Tiago Parente", "POR 176 20 CB", 3);
    assert_eq!((world.find(70), world.find(71)), (Some(7), Some(8)));

    // Nothing but the position tells them apart.
    let mut world = World::new();
    world.player(7, "João Victor", "", "BRA 178 18 RWF", 0);
    world.player(8, "João Victor", "", "BRA 178 18 CB", 0);
    world.member(70, "João Victor", "BRA 178 19 RW", 2);
    assert_eq!(world.find(70), Some(7));
}

/// Then he is not in the save, rather than somebody of a similar name.
#[test]
fn whoever_loses_his_player_to_a_namesake_gets_no_other() {
    let mut world = World::new();
    world.player(7, "Kaiki Bruno", "", "BRA 178 22 LB", 0);
    world.player(8, "Kaiki Bruno Silva", "", "BRA 183 22 LB", 0);
    world.member(70, "Kaiki Bruno", "BRA 183 23 LB", 3);
    assert_eq!(world.find(70), Some(7));
    world.member(71, "Kaiki Bruno", "BRA 178 23 LB", 2);
    assert_eq!((world.find(70), world.find(71)), (None, Some(7)));
}

#[test]
fn elsewhere_a_shorter_name_needs_every_fact() {
    let player = ("Kaiki Bruno Silva", "BRA 178 22 LB");
    assert!(elsewhere(player, ("Kaiki Bruno", "BRA 178 23 LB")));
    assert!(!elsewhere(player, ("Kaiki Bruno", "BRA 23 LB")));
    assert!(!elsewhere(player, ("Kaiki Bruno", "BRA 185 23 LB")));
    assert!(elsewhere(player, ("Kaiki Bruno", "BRA 178 23 ST")));
    assert!(!elsewhere(player, ("Kaiki Bruno", "BRA 178 23 GK")));
    let player = ("Lucas Calegari", "BRA 171 23 RB");
    assert!(elsewhere(player, ("Calegari", "BRA 171 24 RB")));
    assert!(!elsewhere(player, ("Calegari", "BRA 171 24")));
    assert!(!elsewhere(player, ("Calegari", "BRA 24 RB")));
}

#[test]
fn a_common_word_tells_nobody_apart_elsewhere() {
    let mut world = World::new();
    world.player(7, "Wesley Hudson", "WESLEY", "BRA 177 25 RB", 0);
    world.member(70, "Wesley", "BRA 177 26 RB", 2);
    world.others_called("Wesley", 7);
    assert_eq!(world.find(70), Some(7), "one of eight");
    world.others_called("Wesley", 1);
    assert_eq!(world.find(70), None, "one of nine");
}

#[test]
fn how_far_the_game_is_behind_does_not_matter() {
    let mut world = World::new();
    world.player(7, "Everton Pereira", "EVERTON", "FRA 184 18 DMF", 1);
    world.member(70, "Everton", "FRA 183 19 CDM", 1);
    world.player(8, "Dan Sinaté", "", "MLI 181 19 LB", 0);
    world.member(80, "Dan Sinaté", "FRA 20 CB", 2);
    let now = world.identify();
    assert_eq!(now.ages.today(20), 20 + YEARS_BEHIND);
    assert_eq!((world.find(70), world.find(80)), (Some(7), Some(8)));

    let members = world.squads.values_mut().flatten();
    for member in members.filter(|member| member.age > 0) {
        member.age += 5;
    }
    let later = world.identify();
    assert_eq!(later.ages.today(20), 25 + YEARS_BEHIND);
    assert_eq!(later.fotmob_to_pes, now.fotmob_to_pes);
}

#[test]
fn a_player_who_may_be_a_member_is_undecided() {
    let mut world = World::new();
    world.player(7, "Franculino Djú", "FRANCULINO", "GNB 182 21 CF", 1);
    world.player(8, "Jorge Valencia", "VALENCIA", "COL 180 24 CF", 1);
    world.player(9, "Simon Deli", "DELI", "CIV 192 33 CB", 1);
    world.player(10, "Lucas Gazal", "GAZAL", "ARG 185 24 CB", 1);
    world.member(70, "Franculino", "ST", 1);
    world.member(80, "Daniel Valencia", "COL 180 19 ST", 1);
    // Sharing a first name is nothing.
    world.member(90, "Lucas Núñez", "URU 170 30 CM", 1);
    // Unless everything else fits.
    world.player(11, "Khaled Al Jneibi", "KHALED", "UAE 180 29 GK", 1);
    world.member(75, "Khaled Al Senaani", "UAE 182 30 GK", 1);
    world.others_called("Khaled", 2);
    let found = world.identify();
    for member in [70, 75] {
        assert!(!found.fotmob_to_pes.contains_key(&member), "{member}");
    }
    let undecided = HashSet::from([100_007, 100_008, 100_011]);
    assert_eq!(found.undecided[&1], undecided);
    assert_eq!(found.live_squad_ids[&1].len(), 11);
}

#[test]
fn whoever_is_like_a_member_in_everything_but_the_name_may_be_him() {
    let other_name = |player: &str, member: &str| {
        let mut world = World::new();
        world.player(7, "Pedro Gonçalves", "PEDRO G.", player, 1);
        world.member(70, "Pote", member, 1);
        let mut found = world.identify();
        assert_eq!(found.fotmob_to_pes.get(&70), None, "no name in common");
        let names = found.other_names.remove(&1).unwrap_or_default();
        names.get(&100_007).cloned()
    };
    let pedro = "POR 173 27 LWF";
    assert_eq!(
        other_name(pedro, "POR 173 28 LW,CAM").as_deref(),
        Some("Pote")
    );
    for (player, member) in [
        (pedro, "ESP 173 28 LW,CAM"),
        (pedro, "POR 174 28 LW,CAM"),
        (pedro, "POR 173 29 LW,CAM"),
        (pedro, "POR 173 28 CB"),
        (pedro, "POR 173 28"),
        (pedro, "POR 28 LW,CAM"),
        ("173 27 LWF", "POR 173 28 LW,CAM"),
    ] {
        assert_eq!(other_name(player, member), None, "{player} and {member}");
    }

    // Unless one of the two is somebody else.
    let mut world = World::new();
    world.player(7, "Pedro Gonçalves", "PEDRO G.", pedro, 1);
    world.player(8, "Someone New", "SOMEONE", "POR 173 27 LWF", 2);
    world.member(70, "Someone New", "POR 173 28 LW,CAM", 1);
    world.member(80, "Pedro Gonçalves", "POR 173 28 LW,CAM", 1);
    world.member(90, "Nuno Mendes", "POR 173 28 LW,CAM", 1);
    let found = world.identify();
    assert_eq!(found.fotmob_to_pes.len(), 11 + 2);
    assert_eq!(found.other_names, HashMap::new());
}

/// An update found him by the news and brought him here, where nothing but the
/// log tells what it knew.
#[test]
fn whom_an_update_recognized_it_knows_again() {
    let finds = |player: (&str, &str), member: (&str, &str), logged: u32| {
        let mut world = World::new();
        world.player(7, player.0, "", player.1, 1);
        world.member(70, member.0, member.1, 1);
        for word in player.0.split_whitespace() {
            world.others_called(word, 2);
        }
        world.logged.insert(70, 100_000 + logged);
        world.find(70).is_some()
    };
    let nahuel = ("Matías Nahuel", "ESP 172 29 LWF");
    let leiva = ("Nahuel Leiva", "ESP 172 30 LW");
    assert!(finds(nahuel, leiva, 7));
    assert!(!finds(nahuel, leiva, 8));
    // It may have been wrong.
    assert!(!finds(nahuel, ("Nahuel Leiva", "ARG 172 30 LW"), 7));
    let wallace = ("Wallace Fortuna", "BRA 183 24 CF");
    assert!(!finds(wallace, ("Wallace", "BRA 176 25 ST"), 7));
}

#[test]
fn a_higher_threshold_takes_fewer_kinds_of_evidence() {
    let mut world = World::new();
    world.player(7, "Everton Pereira", "EVERTON", "FRA 184 18 DMF", 1);
    world.member(70, "Everton", "FRA 183 19 CDM", 1);
    world.player(8, "Kaiki Bruno Silva", "", "BRA 178 22 LB", 1);
    world.member(80, "Kaiki Bruno", "BRA 178 23 LB", 1);
    let found = |world: &World| [100, 70, 80].map(|id| world.find(id).is_some());
    assert_eq!(found(&world), [true, true, true]);
    world.threshold = 95.0;
    assert_eq!(found(&world), [true, false, true]);
    world.threshold = 100.0;
    assert_eq!(found(&world), [true, false, false]);
}
