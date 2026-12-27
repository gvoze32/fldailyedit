//! How two names of possibly the same person relate, word by word.
//!
//! The game and a provider write one person's name differently: in another
//! order (`Li Hao`, `Hao Li`), with fewer words (`Kaiki Bruno`, `Kaiki`), with
//! short forms (`Josh`, `Joshua`) or initials (`A. Fontanarosa`), or spelled
//! another way (`Alijonov`, `Alidzhanov`). A similarity score cannot tell such
//! a pair from two people who share a word (`Harry Wilson`, `Wilson Harris`);
//! a [`NameLink`] can.

use fl_text::{fold_text, fuzz, name_tokens};

/// What two names have in common, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Link {
    /// Some word: `Lucas Gazal`, `Lucas Núñez`.
    SharedWord,
    /// The last word: `Daniel Valencia`, `Jorge Valencia`.
    FamilyName,
    /// One name is a single word of the other: `Wallace Fortuna`, `Wallace`.
    OneWord,
    /// The two are spelled much alike as a whole: `Kim Jin-Kyu`, `Kim Jin-Gyu`.
    Spelling,
    /// All words of one name, two or more, are in the other.
    WholeName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NameLink {
    pub link: Link,
    /// The names have a word of [`FIRM_LETTERS`] or more letters in common, or
    /// all their words, letter by letter.
    pub firm: bool,
}

const FIRM_LETTERS: usize = 4;
/// Two words this similar are one word in two spellings.
const ALIKE: f64 = 80.0;
const ALIKE_LETTERS: usize = 4;
/// Two whole names this similar are one name in two spellings.
const ALIKE_NAMES: f64 = 85.0;
/// Shortest word that means something; shorter ones only confirm.
const WORD_LETTERS: usize = 3;

/// Words that join names but are none. Providers add and drop them freely.
const PARTICLES: [&str; 24] = [
    "de", "da", "do", "dos", "das", "del", "della", "di", "du", "van", "von", "der", "den", "la",
    "le", "el", "al", "bin", "ibn", "abu", "e", "y", "st", "ii",
];
/// The same goes for these behind a name.
const SUFFIXES: [&str; 3] = ["junior", "iii", "iv"];
/// Other ways to write a word. The family name `Lü` is `Lyu` in passports and
/// `Lv` on keyboards.
const VARIANTS: [(&str, &str); 3] = [("lyu", "lu"), ("lv", "lu"), ("jr", "junior")];
const APOSTROPHES: [char; 7] = ['\'', '’', '‘', '`', '´', 'ʼ', 'ʻ'];

/// A name cut into folded words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Words {
    /// Without particles and suffixes, unless hardly anything else is there
    /// (`Tristan Do`, `Marcos Júnior`, `De Lucca`).
    words: Vec<String>,
    /// What was left out.
    extras: Vec<String>,
    /// Every letter in order, nothing left out and nothing between: some write
    /// `Hajsafi`, some `Haji Safi`.
    letters: String,
}

impl Words {
    pub fn of(name: &str) -> Self {
        let folded = fold_text(&name.replace(APOSTROPHES, ""));
        let usual = |word: &str| {
            let variant = VARIANTS.iter().find(|(variant, _)| *variant == word);
            variant.map_or(word, |(_, usual)| usual).to_owned()
        };
        let all: Vec<String> = name_tokens(&folded).into_iter().map(usual).collect();
        let letters = all.concat();
        let mut words = Vec::new();
        let mut extras = Vec::new();
        for (at, word) in all.iter().enumerate() {
            let is_suffix = at + 1 == all.len() && SUFFIXES.contains(&word.as_str());
            if is_suffix || PARTICLES.contains(&word.as_str()) {
                extras.push(word.clone());
            } else {
                words.push(word.clone());
            }
        }
        if words.len() < 2 {
            words = all;
            extras.clear();
        }
        Self {
            words,
            extras,
            letters,
        }
    }

    /// `De Lucca` is no more than `Lucca`.
    pub fn is_several(&self) -> bool {
        self.words.len() > 1 && !PARTICLES.contains(&self.words[0].as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.words.iter().map(String::as_str)
    }

    /// What this name has in common with another.
    pub fn link(&self, other: &Self) -> Option<NameLink> {
        link(self, other, &[])
    }

    fn with_extras(&self) -> Vec<&str> {
        let extras = self.extras.iter().map(String::as_str);
        self.iter().chain(extras).collect()
    }

    fn sorted(&self) -> Vec<&str> {
        let mut words: Vec<&str> = self.iter().collect();
        words.sort_unstable();
        words
    }

    /// The same for two names of the same words, in whatever order.
    pub(super) fn key(&self) -> String {
        self.sorted().join(" ")
    }

    /// Word by word in the same order only: put in order first, `Wilson
    /// Harris` and `Harry Wilson` look alike too.
    fn is_spelled_like(&self, other: &Self) -> bool {
        self.is_several() && fuzz::ratio(&self.letters, &other.letters) >= ALIKE_NAMES
    }
}

/// How well a word of one name is found in the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Found {
    No,
    /// `A.` for `Alessandro`.
    Initial,
    /// `Josh` for `Joshua`.
    Shortened,
    Alike,
    Exact,
}

fn letters(word: &str) -> usize {
    word.chars().count()
}

fn is_alike(a: &str, b: &str) -> bool {
    letters(a).min(letters(b)) >= ALIKE_LETTERS && fuzz::ratio(a, b) >= ALIKE
}

fn is_shortened(a: &str, b: &str) -> bool {
    letters(a).min(letters(b)) >= WORD_LETTERS && (a.starts_with(b) || b.starts_with(a))
}

fn is_initial(a: &str, b: &str) -> bool {
    letters(a).min(letters(b)) == 1 && (a.starts_with(b) || b.starts_with(a))
}

/// How each of `words` is found among `others`, each of which stands for one
/// word only.
fn find(words: &[String], others: &[&str]) -> Vec<Found> {
    let mut free: Vec<&str> = others.to_vec();
    let mut found = vec![Found::No; words.len()];
    type Test = fn(&str, &str) -> bool;
    let tests: [(Found, Test); 4] = [
        (Found::Exact, |a, b| a == b),
        (Found::Alike, is_alike),
        (Found::Shortened, is_shortened),
        (Found::Initial, is_initial),
    ];
    for (quality, test) in tests {
        for (word, found) in words.iter().zip(&mut found) {
            if *found == Found::No
                && let Some(at) = free.iter().position(|other| test(word, other))
            {
                free.remove(at);
                *found = quality;
            }
        }
    }
    found
}

/// Everything the game calls one player.
#[derive(Debug, Clone, Default)]
pub struct KnownNames {
    full: Vec<Words>,
    /// Words of the name on the shirt, which often is one the full name lacks
    /// (`João Pedro`, `TCHOCA`) or another name (`Nico Yennaris`, `LI KE`).
    /// Its initials mean nothing.
    shirt: Vec<String>,
}

impl KnownNames {
    pub fn new<'a>(names: impl IntoIterator<Item = &'a str>, shirt_name: &str) -> Self {
        let mut full: Vec<Words> = Vec::new();
        for words in names.into_iter().map(Words::of) {
            if !words.words.is_empty() && !full.contains(&words) {
                full.push(words);
            }
        }
        let mut shirt = Words::of(shirt_name).words;
        shirt.retain(|word| letters(word) > 1);
        Self { full, shirt }
    }

    pub fn full(&self) -> &[Words] {
        &self.full
    }

    /// Whether one of these is made of the same words as `name`, in whatever
    /// order: `Hao Li` and `Li Hao`.
    pub fn has_words_of(&self, name: &Words) -> bool {
        self.full
            .iter()
            .any(|known| known.sorted() == name.sorted())
    }

    /// The best link between the provider's `name` and any of these.
    pub fn link(&self, name: &Words) -> Option<NameLink> {
        self.full
            .iter()
            .filter_map(|known| link(name, known, &self.shirt))
            .max()
    }
}

fn link(name: &Words, known: &Words, shirt: &[String]) -> Option<NameLink> {
    let shirt = shirt.iter().filter(|word| !known.words.contains(word));
    let mut all = known.with_extras();
    all.extend(shirt.map(String::as_str));
    let given = name.with_extras();
    let in_known = find(&name.words, &all);
    let in_name = find(&known.words, &given);

    let same_words = !in_known.is_empty() && in_known.iter().all(|&found| found == Found::Exact);
    let with_letters = |least: Found, count: usize| {
        in_known
            .iter()
            .zip(&name.words)
            .any(|(found, word)| *found >= least && letters(word) >= count)
    };
    let firm = same_words || with_letters(Found::Exact, FIRM_LETTERS);
    if !same_words && !with_letters(Found::Shortened, WORD_LETTERS) {
        return None;
    }
    let all_found = |found: &[Found]| !found.contains(&Found::No);
    // An initial says little: `A. Martín Arias` is not `Antonino Martínez`,
    // but `K. Thymianis` is `Konstantinos Thimianis`.
    let initials_count = with_letters(Found::Exact, WORD_LETTERS)
        || with_letters(Found::Alike, ALIKE_LETTERS) && all_found(&in_known) && all_found(&in_name);
    let complete =
        |found: &[Found]| all_found(found) && (initials_count || !found.contains(&Found::Initial));
    let last_word = |found: &[Found]| found.last().is_some_and(|&found| found >= Found::Alike);
    let link = if (complete(&in_known) && name.is_several())
        || (complete(&in_name) && known.is_several())
    {
        Link::WholeName
    } else if name.is_spelled_like(known) {
        Link::Spelling
    } else if complete(&in_known) || complete(&in_name) {
        Link::OneWord
    } else if last_word(&in_known) && last_word(&in_name) {
        Link::FamilyName
    } else {
        Link::SharedWord
    };
    Some(NameLink { link, firm })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link_of(name: &str, known: &str, shirt: &str) -> Option<(Link, bool)> {
        KnownNames::new([known], shirt)
            .link(&Words::of(name))
            .map(|link| (link.link, link.firm))
    }

    #[test]
    fn one_persons_names_are_the_whole_name() {
        for (name, known, shirt) in [
            ("Hao Li", "Li Hao", "LI HAO"),
            ("Joshua Griffiths", "Josh Griffiths", "GRIFFITHS"),
            ("Alessandro Fontanarosa", "A. Fontanarosa", "FONTANAROSA"),
            ("Fredrik Kristensen Dahl", "Fredrik Dahl", "DAHL"),
            ("Mostafa Essam", "Mostafa Abouelela", "M.ESSAM"),
            ("El Chadaille Bitshiabu", "C. Bitshiabu", "BITSHIABU"),
            ("Ange-Loïc N’Gatta", "Ange N'Gatta", "NGATTA"),
            ("Arjany Martha", "Ar'jany Martha", "MARTHA"),
            ("Zhuoyi Lyu", "Lü Zhuoyi", "ZHUOYI"),
            ("Li Ke", "Nico Yennaris", "LI KE"),
            ("Siroch Chatthong", "Sirod Chatthong", "SIROCH"),
            ("Daniel Neil", "Dan Neil", "NEILL"),
            ("Eiji Hirao", "E. Hirao", "HIRAO"),
            ("Riyadh Sharahili", "Riad Sharahili", "SHARAHILI"),
            // Particles and suffixes come and go, unless they are the name.
            ("Hélio e Silva", "Hélio Silva", ""),
            ("Serge Ngoma", "Serge Ngoma Jr.", "NGOMA"),
            ("Júnior Todinho", "Todinho Júnior", "TODINHO"),
            ("Marcos Júnior", "Marcos Jr.", "MARCOS JR."),
            ("Changjie Du", "Du Changjie", "DU CHANGJIE"),
            ("Arlet Junior Zé", "Junior Zé", "ZE"),
            ("Junior Zé", "Arlet Junior Zé", "ZE"),
        ] {
            assert_eq!(
                link_of(name, known, shirt),
                Some((Link::WholeName, true)),
                "{name} / {known}"
            );
        }
        // No long word is the same, letter by letter.
        for (name, known) in [
            ("Dmitri Vorobyov", "Dmitriy Vorobyev"),
            ("Matthew Orr", "Matt Orr"),
            ("Konstantinos Thimianis", "K. Thymianis"),
        ] {
            let link = link_of(name, known, "");
            assert_eq!(link, Some((Link::WholeName, false)), "{name} / {known}");
        }
        for (name, known) in [
            ("Ehsan Haji Safi", "Ehsan Hajsafi"),
            ("Il-Kyu Park", "Ilgyu Park"),
            ("Kim Jin-Gyu", "Kim Jin-Kyu"),
            ("Saleh Abu Al Shamat", "Saleh Aboulshamat"),
            ("Chiheb Jbeli", "Chiheb Jebali"),
            // Not even that: three letters are too few to be alike.
            ("Sota Yamamoto", "Ota Yamamoto"),
        ] {
            let link = link_of(name, known, "").map(|(link, _)| link);
            assert_eq!(link, Some(Link::Spelling), "{name} / {known}");
        }
    }

    #[test]
    fn people_who_share_a_word_only_share_a_word() {
        for (name, known) in [
            ("Wilson Harris", "Harry Wilson"),
            ("Agustín Bono", "Agustín Griguol"),
            ("Francesco Pio D'Alterio", "Francesco Donati"),
            ("James Andrew Clarridge", "James Abankwah"),
            ("Rodrigo Rêgo", "Rodrigo Moreno"),
            ("Văn Thành Lê", "Nguyen Thanh Binh"),
            ("Liu Yang", "Liu Bin"),
            // Both words are like the first one.
            ("Gonzalo Alassia", "Gonzalo González"),
        ] {
            let link = link_of(name, known, "").map(|(link, _)| link);
            assert_eq!(link, Some(Link::SharedWord), "{name} / {known}");
        }
        let link = link_of("Gonzalo González", "Gonzalo Alassia", "GONZALO");
        assert_eq!(link, Some((Link::SharedWord, true)));
        assert_eq!(
            link_of("Taha Khenissi", "Ahmed Khenisi", ""),
            Some((Link::FamilyName, false))
        );
        assert_eq!(
            link_of("Daniel Val", "Jorge Valencia", ""),
            Some((Link::SharedWord, false))
        );
        assert_eq!(
            link_of("Sambaly Keïta", "Naby Keïta", "KEITA"),
            Some((Link::FamilyName, true))
        );
        assert_eq!(link_of("Dylan Glaby", "Julián Fernández", ""), None);
        // `e` joins names in Portuguese, but not in front.
        assert_eq!(
            link_of("Hayato Hirao", "E. Hirao", "HIRAO"),
            Some((Link::FamilyName, true))
        );
        assert_eq!(link_of("Li Xin", "Nico Yennaris", "LI KE"), None);
        assert_eq!(link_of("", "Wallace", "WALLACE"), None);
        // Initials only confirm, and only a word that is the same.
        assert_eq!(link_of("Thiago Acosta", "A. De la Cuesta", ""), None);
        for (name, known) in [
            ("Antonino Martínez", "A. Martín Arias"),
            ("Will Lankshear", "L Williams-Barnett"),
            ("John Williams", "J. Will"),
        ] {
            let link = link_of(name, known, "");
            assert_eq!(link, Some((Link::SharedWord, false)), "{name} / {known}");
        }
        // The initials of the shirt stand for the given name, not for any.
        assert_eq!(
            link_of("Ziteng Wang", "Wang Ziming", "WANG Z.M."),
            Some((Link::SharedWord, true))
        );
    }

    #[test]
    fn names_of_the_same_words_are_the_same() {
        let is_same = |name: &str, known: &str| {
            KnownNames::new(["Somebody Else", known], "").has_words_of(&Words::of(name))
        };
        for (name, known) in [
            ("Hao Li", "Li Hao"),
            ("Hélio e Silva", "Hélio Silva"),
            ("José de la Rosa", "José Rosa"),
            ("Serge Ngoma", "Serge Ngoma Jr."),
            ("Marcos Júnior", "Marcos Jr."),
            ("Bin Xu", "Xu Bin"),
        ] {
            assert!(is_same(name, known), "{name} / {known}");
        }
        // These would leave a single word.
        assert!(!is_same("Marcos Júnior", "Marcos"));
        assert!(!is_same("Tristan Do", "Tristan"));
    }

    #[test]
    fn the_best_of_several_names_counts() {
        let known = KnownNames::new(["Wallace Fortuna", "Wallace Silva", "Wallace"], "");
        let link = known.link(&Words::of("Wallace Silva"));
        assert_eq!(link.map(|link| link.link), Some(Link::WholeName));
    }

    #[test]
    fn a_single_word_is_one_word_of_the_other_name() {
        for (name, known, shirt) in [
            ("Wallace", "Wallace Fortuna", "WALLACE"),
            ("Tchoca", "João Pedro", "TCHOCA"),
            ("Oscar Sjöstrand", "Oscar", "OSCAR"),
            ("Trincão", "Francisco Trincão", "TRINCÃO"),
            ("De Lucca", "Patrick de Lucca", "PATRICK"),
            ("Patrick de Lucca", "De Lucca", ""),
            ("Ni", "Ni Rodrigues", "NI"),
        ] {
            let link = link_of(name, known, shirt);
            assert_eq!(link, Some((Link::OneWord, true)), "{name} / {known}");
        }
        for (name, known) in [
            ("Luanzinho", "Luan Pereira"),
            ("Bomba", "Marc Bombardó"),
            ("Mada", "Ander Madariaga"),
            ("Alisson", "Allison"),
        ] {
            let link = link_of(name, known, "");
            assert_eq!(link, Some((Link::OneWord, false)), "{name} / {known}");
        }
    }
}
