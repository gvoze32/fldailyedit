//! What tells one club's name from another's, however it is written.

use std::collections::BTreeSet;

use fl_text::{category_markers, clean_club_name, fuzz, normalize_alnum};

/// What some words of club names are abroad, and at home.
const HOME_WORDS: [(&str, &str); 27] = [
    (" a coruna ", " la coruna "),
    (" air force ", " al quwa al jawiya "),
    (" andijan ", " andijon "),
    (" belgrade ", " beograd "),
    (" ca ", " atletico "),
    (" ceres negros ", " united city "),
    (" dynamo ", " dinamo "),
    (" goianiense ", " go "),
    (" guadalajara ", " chivas "),
    (" hanoi ", " ha noi "),
    (" istiqlol ", " istiklol "),
    (" khaldiya ", " khalidiyah "),
    (" krylia ", " krylya "),
    (" mineiro ", " mg "),
    (" moscow ", " moskva "),
    (" muang thong ", " muangthong "),
    (" munich ", " munchen "),
    (" okhdood ", " akhdoud "),
    (" oud heverlee ", " oh "),
    (" prague ", " praha "),
    (" red bull ", " rb "),
    (" red bulls ", " rb "),
    (" rennais ", " rennes "),
    (" saint ", " st "),
    (" sint ", " st "),
    (" tolyatti ", " togliatti "),
    (" warsaw ", " warszawa "),
];

/// Words that never tell one club from another.
const FILLER_WORDS: [&str; 18] = [
    "a", "al", "and", "bk", "boldklub", "clube", "da", "de", "del", "di", "do", "e", "el", "la",
    "of", "royal", "the", "y",
];

/// How second teams are called that have a name of their own.
const SECOND_TEAMS: [&str; 18] = [
    " atletico madrileno ",
    " barca atletic ",
    " barcelona atletic ",
    " betis deportivo ",
    " bilbao athletic ",
    " castilla ",
    " celta fortuna ",
    " deportivo fabril ",
    " elche ilicitano ",
    " futures ",
    " jong ",
    " mestalla ",
    " milan futuro ",
    " nxt ",
    " rayo cantabria ",
    " sevilla atletico ",
    " sl16 ",
    " young reds ",
];

/// Those that have nothing of their club's name, or nothing that tells it from
/// others, by [`club_key`]; and what the club's has.
const SECOND_TEAMS_OF: [(&str, &str); 9] = [
    ("atletico madrileno", "atletico madrid"),
    ("barca atletic", "barcelona"),
    ("deportivo fabril", "coruna"),
    ("nxt", "brugge"),
    ("rayo cantabria", "santander"),
    ("rc deportivo fabril", "coruna"),
    ("rsca futures", "anderlecht"),
    ("sl16", "standard"),
    ("young reds", "antwerp"),
];

/// Which of a club's teams a name means: `women`, `u19`, `ii`. Empty for the
/// first one.
pub fn team_markers(name: &str) -> BTreeSet<String> {
    let mut markers = category_markers(name);
    let key = format!(" {} ", normalize_alnum(name));
    let mut words = name.split_whitespace();
    let is_second = SECOND_TEAMS.iter().any(|team| key.contains(team))
        // `Zenit-2 St. Petersburg`, `Columbus Crew 2`, `Real Madrid C`
        || words.clone().any(|word| word.ends_with("-2"))
        || words
            .next_back()
            .is_some_and(|last| ["2", "3", "III", "C"].contains(&last));
    if is_second {
        markers.insert("ii".to_owned());
    }
    // As FotMob has it.
    if name.ends_with("(W)") {
        markers.insert("women".to_owned());
    }
    markers
}

/// Whether both names mean the first team, or both the same other one.
pub fn same_team(a: &str, b: &str) -> bool {
    team_markers(a) == team_markers(b)
}

/// Whether `name` is the second or a youth team of the club called `own`
/// (`Jong KAA Gent`, `Anderlecht Futures`). `is_common`: many clubs have the
/// word in their name.
pub fn is_team_of(name: &str, own: &str, is_common: impl Fn(&str) -> bool) -> bool {
    if team_markers(name).is_empty() {
        return false;
    }
    let (key, own) = (club_key(name), club_key(own));
    let has = |key: &str, word: &str| key.split_whitespace().any(|other| same_word(word, other));
    if let Some((_, club)) = SECOND_TEAMS_OF.iter().find(|(team, _)| *team == key) {
        return club.split_whitespace().all(|word| has(&own, word));
    }
    let mut telling = telling_words(&own).filter(|word| !is_common(word));
    telling.any(|word| has(&key, word))
        || !own.is_empty() && own.split_whitespace().all(|word| has(&key, word))
}

/// A club name reduced to what tells clubs apart: folded, without `FC`, `CF`
/// and the like, without punctuation and with the [`HOME_WORDS`] (`FC St.
/// Pauli` and `St Pauli F.C.` are `st pauli`, `Bayern Munich` is `bayern
/// munchen`).
pub fn club_key(name: &str) -> String {
    let cleaned = normalize_alnum(&clean_club_name(&join_initials(name)));
    let mut key = format!(" {cleaned} ");
    for (abroad, home) in HOME_WORDS {
        if key.contains(abroad) {
            key = key.replace(abroad, home);
        }
    }
    key.trim().to_owned()
}

/// `F.C.` as `FC`, `S.L.` as `SL`.
fn join_initials(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let is_initial =
        |at: usize| chars[at].is_alphabetic() && (at == 0 || !chars[at - 1].is_alphanumeric());
    chars
        .iter()
        .enumerate()
        .filter(|&(at, &c)| !(c == '.' && at > 0 && is_initial(at - 1)))
        .map(|(_, &c)| c)
        .collect()
}

pub fn is_filler(word: &str) -> bool {
    FILLER_WORDS.contains(&word)
}

/// Words shorter than this tell clubs apart only together with others (`al`,
/// `mg`).
const TELLING_LETTERS: usize = 3;

/// The words of a [`club_key`] that may tell clubs apart by themselves.
pub fn telling_words(key: &str) -> impl Iterator<Item = &str> {
    words_of(key).filter(|word| word.len() >= TELLING_LETTERS)
}

/// The same word in two spellings: `brest` and `brestois`, `tongliang` and
/// `tonglianglong`, `larisa` and `larissa` (not `barnsley` and `burnley`).
pub fn same_word(a: &str, b: &str) -> bool {
    is_word_like(a, b, 90.0)
}

/// Perhaps the same word: `istiqlol` and `istiklol`, but `barnsley` and
/// `burnley` too.
pub fn may_be_same_word(a: &str, b: &str) -> bool {
    is_word_like(a, b, 80.0)
}

fn is_word_like(a: &str, b: &str, least_ratio: f64) -> bool {
    let shorter = a.chars().count().min(b.chars().count());
    a == b
        || (shorter >= 4 && (a.starts_with(b) || b.starts_with(a)))
        || (shorter >= 6 && fuzz::ratio(a, b) >= least_ratio)
}

/// Whether the same words make up both [`club_key`]s (`new york rb` and `rb
/// new york`).
pub fn same_words(a: &str, b: &str) -> bool {
    let sorted = |key: &str| {
        let mut words: Vec<String> = key.split_whitespace().map(str::to_owned).collect();
        words.sort_unstable();
        words
    };
    sorted(a) == sorted(b)
}

/// What two clubs' names have in common.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedPart {
    /// Words of the first name, or the initials that are the second.
    pub words: Vec<String>,
    /// One of the names has nothing else to it.
    pub is_whole_name: bool,
}

impl SharedPart {
    /// Of two [`club_key`]s; `None` when they have nothing in common that
    /// tells a club from others.
    pub fn of(a: &str, b: &str) -> Option<Self> {
        if initials(a) == b {
            return Some(Self {
                words: vec![b.to_owned()],
                is_whole_name: true,
            });
        }
        let all_a: Vec<String> = words_of(a).map(str::to_owned).collect();
        let all_b: Vec<String> = words_of(b).map(str::to_owned).collect();
        let shared = |name: &[String], other: &[String]| -> Vec<String> {
            let is_shared = |word: &&String| other.iter().any(|own| same_word(word, own));
            name.iter().filter(is_shared).cloned().collect()
        };
        let words = shared(&all_a, &all_b);
        let is_whole_name = words.len() == all_a.len() || shared(&all_b, &all_a) == all_b;
        let tells = is_whole_name || words.iter().any(|word| word.len() >= TELLING_LETTERS);
        (tells && !words.is_empty()).then_some(Self {
            words,
            is_whole_name,
        })
    }

    /// Whether a third [`club_key`] has all of it as well.
    pub fn is_in(&self, key: &str) -> bool {
        let has = |word: &String| key.split_whitespace().any(|other| same_word(word, other));
        self.words.iter().all(has) || self.words == [initials(key)]
    }
}

fn words_of(key: &str) -> impl Iterator<Item = &str> {
    key.split_whitespace().filter(|word| !is_filler(word))
}

/// `odense boldklub` is `ob`, `aarhus gf` is `agf`.
fn initials(key: &str) -> String {
    key.split_whitespace()
        .filter(|word| !matches!(*word, "de" | "do" | "da" | "of" | "the"))
        .flat_map(|word| {
            let kept = if word.chars().count() <= 2 { 2 } else { 1 };
            word.chars().take(kept)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_same_however_the_name_is_written() {
        for (one, other) in [
            ("FC St. Pauli", "St Pauli F.C."),
            ("Bayern Munich", "FC Bayern München"),
            ("Sint-Truiden VV", "St. Truiden"),
            ("Atlético Goianiense", "Atletico GO"),
            ("Red Bull Salzburg", "RB Salzburg"),
        ] {
            assert_eq!(club_key(one), club_key(other), "{one} / {other}");
        }
        assert_ne!(club_key("Santa Fe"), club_key("Sta. Fe"));
        assert_eq!(club_key("FC"), "");
    }

    #[test]
    fn the_order_of_the_words_does_not_matter() {
        let key = |name| club_key(name);
        assert!(same_words(&key("New York RB"), &key("Red Bull New York")));
        assert!(!same_words(&key("New York RB"), &key("New York City")));
    }

    #[test]
    fn a_word_is_known_in_another_spelling() {
        for (one, other) in [
            ("brestois", "brest"),
            ("larisa", "larissa"),
            ("olympiakos", "olympiacos"),
        ] {
            assert!(same_word(one, other) && same_word(other, one), "{one}");
        }
        // Too short to be alike, or no more than alike.
        for (one, other) in [("inn", "inns"), ("lille", "lilla"), ("barnsley", "burnley")] {
            assert!(!same_word(one, other), "{one}");
        }
        assert!(may_be_same_word("barnsley", "burnley"));
        assert!(!may_be_same_word("lille", "lilla"));
    }

    #[test]
    fn second_teams_are_told_from_the_first() {
        for name in [
            "Bayern München II",
            "Columbus Crew 2",
            "Zenit-2 St. Petersburg",
            "Real Madrid C",
            "CSKA Sofia III",
            "Jong Ajax",
            "Real Madrid Castilla",
            "Barça Atlètic",
            "Bilbao Athletic",
            "Celta Fortuna",
            "Milan Futuro",
            "Club NXT",
        ] {
            assert!(team_markers(name).contains("ii"), "{name}");
        }
        for name in [
            "Schalke 04",
            "1. FC Köln",
            "2 de Mayo",
            "Athletic Bilbao",
            "Atlètic Club d'Escaldes",
            "Fortuna Sittard",
            "Young Boys",
            "D.C. United",
            "Asteras Tripolis F.C.",
            "Tukums 2000",
        ] {
            assert!(team_markers(name).is_empty(), "{name}");
        }
        assert!(same_team("Columbus Crew 2", "Columbus Crew II"));
        assert!(!same_team("Columbus Crew 2", "Columbus Crew"));
        assert!(same_team("Arsenal (W)", "Arsenal Women"));
        assert!(!same_team("Ajax U19", "Ajax"));
    }

    #[test]
    fn a_second_team_is_no_other_club() {
        let is_common = |word: &str| ["real", "city", "atletico"].contains(&word);
        for (name, own) in [
            ("Jong KAA Gent", "Gent"),
            ("Barça Atlètic", "FC Barcelona"),
            ("Barcelona Atlètic", "FC Barcelona"),
            ("VfB Stuttgart II", "VfB Stuttgart"),
            ("Real Madrid Castilla", "Real Madrid CF"),
            ("Real Sociedad B", "Real Sociedad de Fútbol"),
            ("Jong AZ", "AZ"),
            ("Club NXT", "Club Brugge"),
            ("RSCA Futures", "RSC Anderlecht"),
            ("Anderlecht Futures", "RSC Anderlecht"),
            ("SL16 FC", "Standard Liège"),
            ("Milan Futuro", "AC Milan"),
            ("Celta Fortuna", "Celta Vigo"),
            ("Atlético Madrileño", "Atlético de Madrid"),
            ("Sevilla Atlético", "Sevilla FC"),
            ("RC Deportivo Fabril", "Deportivo La Coruña"),
            ("Young Reds", "Royal Antwerp"),
            ("Orlando City B", "Orlando City SC"),
        ] {
            assert!(is_team_of(name, own, is_common), "{name} / {own}");
        }
        for (name, own) in [
            ("Union SG", "Gent"),
            ("Real Oviedo", "Real Madrid"),
            ("Real Sociedad B", "Real Madrid"),
            ("St. Louis City", "Orlando City"),
            ("Milan Futuro", "Empoli"),
            ("Barça Atlètic", "Real Betis"),
            ("Atlético Madrileño", "Real Madrid"),
            ("Villarreal B", "Rayo Vallecano"),
            ("Free Agent", "FC"),
            // Clubs of one town.
            ("Bristol Rovers", "Bristol City"),
            ("Fortuna Köln", "1. FC Köln"),
            ("RKAV Volendam", "FC Volendam"),
            ("Sydney Olympic", "Sydney FC"),
            ("Dinamo Minsk", "Dinamo"),
        ] {
            assert!(!is_team_of(name, own, is_common), "{name} / {own}");
        }
    }

    #[test]
    fn short_words_tell_no_club_from_others() {
        let words = |name| -> Vec<String> {
            let key = club_key(name);
            telling_words(&key).map(str::to_owned).collect()
        };
        assert_eq!(words("Atlético MG"), ["atletico"]);
        assert_eq!(words("Al Ahli Saudi"), ["ahli", "saudi"]);
        assert_eq!(words("Royal Antwerp"), ["antwerp"]);
    }

    #[test]
    fn two_names_share_what_tells_a_club_from_others() {
        let shared = |a: &str, b: &str| {
            let part = SharedPart::of(&club_key(a), &club_key(b))?;
            Some((part.words.join(" "), part.is_whole_name))
        };
        for (own, other, words) in [
            ("Inter Milan", "Inter", "inter"),
            ("Stade Brestois", "Brest", "brestois"),
            ("AZ", "AZ Alkmaar", "az"),
            ("AZ Alkmaar", "AZ", "az"),
            ("El Ahly Cairo", "Al Ahly SC", "ahly"),
            ("Los Angeles Galaxy", "LA Galaxy", "galaxy"),
            ("Aarhus GF", "AGF", "agf"),
            ("Odense Boldklub", "OB", "ob"),
            ("Clube de Regatas do Brasil", "CRB", "crb"),
        ] {
            assert_eq!(
                shared(own, other),
                Some((words.to_owned(), true)),
                "{own} / {other}"
            );
        }
        for (own, other, words) in [
            ("Central Córdoba", "Instituto Córdoba", "cordoba"),
            ("Volos NPS", "NFC Volos", "volos"),
        ] {
            assert_eq!(
                shared(own, other),
                Some((words.to_owned(), false)),
                "{own} / {other}"
            );
        }
        for (own, other) in [
            ("Al Najma", "Al Najaf"),
            ("Club de Gimnasia", "Defensores de Belgrano"),
            ("Deportivo MG", "Atlético MG"),
            ("AGF", "Aarhus GF"),
            ("Clube", "Santos"),
        ] {
            assert_eq!(shared(own, other), None, "{own} / {other}");
        }
    }

    #[test]
    fn a_third_club_may_have_it_too() {
        let is_in = |a: &str, b: &str, third: &str| {
            let part = SharedPart::of(&club_key(a), &club_key(b)).unwrap();
            part.is_in(&club_key(third))
        };
        assert!(is_in("Atlético Madrid", "Atlético", "Atlético Mineiro"));
        assert!(is_in("Vitória SC", "Vitória", "Vitória de Setúbal"));
        assert!(!is_in(
            "Central Córdoba SdE",
            "Central Córdoba",
            "Rosario Central"
        ));
        assert!(is_in("Aarhus GF", "AGF", "Aalborg Gymnastik Forening"));
        assert!(!is_in("Aarhus GF", "AGF", "Aarhus Fremad"));
    }
}
