//! Whose starting XI a run changed, for the report.

use std::collections::BTreeMap;

use fl_save::edit_file::EditFile;

use crate::report::LineupChange;

/// The players of each club's starting XI.
pub(super) struct Lineups(BTreeMap<u32, Vec<u32>>);

impl Lineups {
    pub(super) fn of(edit: &EditFile) -> Self {
        let clubs = edit.club_team_ids().iter();
        let lineup = |&club: &u32| Some((club, edit.team_starters(club)?));
        Self(clubs.filter_map(lineup).collect())
    }

    /// Who came into the starting XI of each club after `earlier`, and who is
    /// out of it, by the name of the club. The place in it does not matter.
    pub(super) fn changes_since(
        &self,
        earlier: &Self,
        club_name: impl Fn(u32) -> String,
        player_name: impl Fn(u32) -> String,
    ) -> Vec<LineupChange> {
        let nobody = Vec::new();
        let mut changes: Vec<LineupChange> = Vec::new();
        for (club, now) in &self.0 {
            let before = earlier.0.get(club).unwrap_or(&nobody);
            let only_in = |these: &[u32], others: &[u32]| -> Vec<String> {
                let missing = these.iter().filter(|player| !others.contains(player));
                missing.map(|&player| player_name(player)).collect()
            };
            let (incoming, outgoing) = (only_in(now, before), only_in(before, now));
            if !incoming.is_empty() || !outgoing.is_empty() {
                changes.push(LineupChange {
                    club: club_name(*club),
                    incoming,
                    outgoing,
                });
            }
        }
        changes.sort_by(|a, b| a.club.cmp(&b.club));
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lineups(clubs: &[(u32, &[u32])]) -> Lineups {
        let clubs = clubs.iter().map(|&(club, players)| (club, players.into()));
        Lineups(clubs.collect())
    }

    #[test]
    fn only_who_came_and_who_went_counts() {
        let before = lineups(&[
            (1, &[10, 11, 12]),
            (2, &[20, 21]),
            (3, &[30]),
            (5, &[50]),
            (6, &[60, 61]),
        ]);
        let after = lineups(&[
            (1, &[12, 13, 11]),
            (2, &[21, 20]),
            (3, &[31]),
            (4, &[40]),
            (6, &[61]),
        ]);
        let changes = after.changes_since(
            &before,
            |club| format!("Club {}", 9 - club),
            |player| format!("P{player}"),
        );
        let rows: Vec<(&str, String, String)> = changes
            .iter()
            .map(|c| (&*c.club, c.incoming.join(","), c.outgoing.join(",")))
            .collect();
        let row =
            |club, incoming: &str, outgoing: &str| (club, incoming.to_owned(), outgoing.to_owned());
        assert_eq!(
            rows,
            [
                row("Club 3", "", "P60"),
                row("Club 5", "P40", ""),
                row("Club 6", "P31", "P30"),
                row("Club 8", "P13", "P10"),
            ]
        );
    }
}
