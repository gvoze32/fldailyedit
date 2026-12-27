//! The real names of the clubs that PES 2021 calls otherwise.
//!
//! The game has no licence for many clubs. Unpatched, it makes their names of
//! a town and the first letters of their colours (`CHELSEA B`, `LOMBARDIA NA`)
//! and writes these into every save. No football site knows a club by them.

use fl_text::normalize_alnum;

/// The game's name, by [`normalize_alnum`], and the real one. Its clubs are
/// those of the season 2020/21.
const REAL_NAMES: [(&str, &str); 96] = [
    // England
    ("aston rb", "Aston Villa"),
    ("barnsley r", "Barnsley"),
    ("birmingham b", "Birmingham City"),
    ("blackburn bw", "Blackburn Rovers"),
    ("bournemouth rb", "AFC Bournemouth"),
    ("brentford rw", "Brentford"),
    ("brighton wb", "Brighton & Hove Albion"),
    ("bristol r", "Bristol City"),
    ("burnley rb", "Burnley"),
    ("cardiff b", "Cardiff City"),
    ("charlton rw", "Charlton Athletic"),
    ("chelsea b", "Chelsea"),
    ("coventry b", "Coventry City"),
    ("crystal palace rb", "Crystal Palace"),
    ("derby wb", "Derby County"),
    ("everton b", "Everton"),
    ("fulham w", "Fulham"),
    ("huddersfield bw", "Huddersfield Town"),
    ("hull ob", "Hull City"),
    ("leeds w", "Leeds United"),
    ("leicester b", "Leicester City"),
    ("liverpool r", "Liverpool"),
    ("luton wo", "Luton Town"),
    ("manchester b", "Manchester City"),
    ("middlesbrough rw", "Middlesbrough"),
    ("millwall bw", "Millwall"),
    ("newcastle wb", "Newcastle United"),
    ("norwich yg", "Norwich City"),
    ("nottingham rw", "Nottingham Forest"),
    ("preston wb", "Preston North End"),
    ("queen s park bw", "Queens Park Rangers"),
    ("reading bw", "Reading"),
    ("rotherham rw", "Rotherham United"),
    ("sheffield bw", "Sheffield Wednesday"),
    ("sheffield rb", "Sheffield United"),
    ("southampton rw", "Southampton"),
    ("stoke rw", "Stoke City"),
    ("swansea w", "Swansea City"),
    ("tottenham wb", "Tottenham Hotspur"),
    ("watford by", "Watford"),
    ("west bromwich wb", "West Bromwich Albion"),
    ("west ham rb", "West Ham United"),
    ("wigan bw", "Wigan Athletic"),
    ("wolverhampton yb", "Wolverhampton Wanderers"),
    ("wycombe b", "Wycombe Wanderers"),
    // Spain
    ("alava ab", "Deportivo Alavés"),
    ("albacete bn", "Albacete"),
    ("alcorcon aa", "Alcorcón"),
    ("almeria rb", "Almería"),
    ("bilbao br", "Athletic Club"),
    ("cadiz aa", "Cádiz"),
    ("eibar ar", "Eibar"),
    ("elche bv", "Elche"),
    ("extremadura ar", "Extremadura"),
    ("fuenlabrada a", "Fuenlabrada"),
    ("getafe a", "Getafe"),
    ("gijon rb", "Sporting Gijón"),
    ("girona r", "Girona"),
    ("granada rb", "Granada"),
    ("huesca ra", "Huesca"),
    ("la coruna ab", "Deportivo La Coruña"),
    ("las palmas aa", "Las Palmas"),
    ("leganes ab", "Leganés"),
    ("levante ra", "Levante"),
    ("llobregat ab", "Espanyol"),
    ("lugo rb", "Lugo"),
    ("madrid chamartin b", "Real Madrid"),
    ("madrid rosas rb", "Atlético Madrid"),
    ("malaga ab", "Málaga"),
    ("mallorca rn", "Mallorca"),
    ("miranda de ebro rn", "Mirandés"),
    ("numancia r", "Numancia"),
    ("oviedo a", "Real Oviedo"),
    ("pamplona ra", "Osasuna"),
    ("ponferrada ab", "Ponferradina"),
    ("santander vb", "Racing Santander"),
    ("sevilla nervion br", "Sevilla"),
    ("sevilla triana vb", "Real Betis"),
    ("tenerife ab", "Tenerife"),
    ("valencia bn", "Valencia"),
    ("valladolid mb", "Real Valladolid"),
    ("vallecas br", "Rayo Vallecano"),
    ("vasco gipuzkoa ab", "Real Sociedad"),
    ("vigo ab", "Celta Vigo"),
    ("villarreal a", "Villarreal"),
    ("zaragoza ba", "Real Zaragoza"),
    // Italy
    ("brescia ba", "Brescia"),
    ("lombardia na", "Inter"),
    ("milano rn", "AC Milan"),
    // Elsewhere
    ("esbjerg bh", "Esbjerg fB"),
    ("hobro gb", "Hobro IK"),
    ("madeira bp", "Nacional"),
    ("orenburg bs", "Orenburg"),
    ("samara zbs", "Krylya Sovetov Samara"),
    ("sao paulo barra funda v", "Palmeiras"),
    ("silkeborg rh", "Silkeborg IF"),
];

/// Clubs with the name of a better known one: that name, FotMob's code of
/// their country, and what tells them from it.
const NAMESAKES: [(&str, &str, &str); 2] = [
    ("arsenal", "ARG", "Arsenal de Sarandí"),
    ("everton", "CHI", "Everton de Viña del Mar"),
];

/// The real name of the club that PES 2021 calls `name`, if that is not it.
/// `countries` are FotMob's codes for the club's country, if known.
pub fn real_name(name: &str, countries: &[&str]) -> Option<&'static str> {
    let key = normalize_alnum(name);
    let made_up = REAL_NAMES.iter().find(|(name, _)| *name == key);
    let namesake = NAMESAKES
        .iter()
        .find(|(name, country, _)| *name == key && countries.contains(country));
    made_up
        .map(|(_, real)| *real)
        .or(namesake.map(|(_, _, real)| *real))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn made_up_names_are_known_however_they_are_written() {
        assert_eq!(real_name("CHELSEA B", &["ENG"]), Some("Chelsea"));
        assert_eq!(real_name("Chelsea B", &[]), Some("Chelsea"));
        assert_eq!(real_name("LEGANÉS AB", &["ESP"]), Some("Leganés"));
        let rangers = Some("Queens Park Rangers");
        assert_eq!(real_name("QUEEN'S PARK BW", &["ENG"]), rangers);
        assert_eq!(real_name("QUEEN’S PARK BW", &["ENG"]), rangers);
    }

    #[test]
    fn real_names_stay() {
        for name in ["CHELSEA", "Chelsea FC", "MANCHESTER UNITED", "WILLEM II"] {
            assert_eq!(real_name(name, &["ENG"]), None, "{name}");
        }
    }

    #[test]
    fn namesakes_are_told_apart_by_their_country() {
        assert_eq!(real_name("ARSENAL", &["ENG"]), None);
        assert_eq!(real_name("ARSENAL", &["ARG"]), Some("Arsenal de Sarandí"));
        assert_eq!(real_name("ARSENAL", &[]), None);
        let chilean = Some("Everton de Viña del Mar");
        assert_eq!(real_name("EVERTON", &["CHI", "CHL"]), chilean);
        assert_eq!(real_name("EVERTON B", &["ENG"]), Some("Everton"));
    }

    #[test]
    fn the_table_is_in_order() {
        let keys: HashSet<&str> = REAL_NAMES.iter().map(|(name, _)| *name).collect();
        let real: HashSet<&str> = REAL_NAMES.iter().map(|(_, real)| *real).collect();
        assert_eq!(
            (keys.len(), real.len()),
            (REAL_NAMES.len(), REAL_NAMES.len())
        );
        let names = keys.into_iter().chain(NAMESAKES.map(|(name, _, _)| name));
        for name in names {
            assert_eq!(normalize_alnum(name), name);
        }
    }
}
