//! Transfers the plan did not apply, with stable reason codes.

use std::collections::HashSet;

use chrono::NaiveDate;
use fl_sources::dates::parse_iso_datetime;
use fl_sources::model::{SquadMember, Transfer};
use serde::{Deserialize, Serialize};

use super::teams::SaveClubs;
use super::types::{MatchedTransfer, Side};

/// Source label of rows derived from live squads rather than a feed event.
pub const SNAPSHOT_SOURCE: &str = "fotmob_squad";

/// Reasons that can resolve on their own: the evidence is merely missing or
/// not yet effective, so the next run should look at the event again. Every
/// other reason is a verdict on the event itself and must not keep the scrape
/// window open forever.
const RETRYABLE_REASONS: [&str; 7] = [
    NOT_YET_EFFECTIVE,
    STILL_IN_SQUAD,
    "source_snapshot_missing",
    "snapshot_incomplete",
    "snapshot_coverage_low",
    "destination_roster_full",
    CLUBS_UNREAD,
];

/// The move has been announced and starts later.
pub(super) const NOT_YET_EFFECTIVE: &str = "not_yet_effective";
/// The loan has ended, and the player is not at the club any more.
pub(super) const LOAN_OVER: &str = "loan_over";
/// The live squad of the club a player is said to have left still has him.
pub(super) const STILL_IN_SQUAD: &str = "still_in_squad";
const CLUBS_UNREAD: &str = "clubs_unread";

/// Why a player missing from his club's live squad stays there anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HeldRelease {
    /// The squad has somebody of a similar name whom nobody else goes by.
    SimilarName,
    /// The squad has somebody of this name, who is nobody else of the save and
    /// like him in everything else.
    OtherName(String),
    /// He is said to have joined this club, which is or may be one of the save
    /// and whose squad was not seen.
    JoinedUnseen(String),
    /// He has left the club he had joined, and the squad of his old one was
    /// not seen.
    OwnClubUnseen(String),
    /// He is this old, and live squads leave out most of an academy.
    Young(u32),
    /// This many squads were not seen, and he may have joined one of them.
    ClubsUnread(usize),
}

impl HeldRelease {
    fn reason(&self) -> &'static str {
        match self {
            Self::SimilarName => "similar_name_in_squad",
            Self::OtherName(_) => "other_name_in_squad",
            Self::JoinedUnseen(_) | Self::OwnClubUnseen(_) => "new_club_unconfirmed",
            Self::Young(_) => "young_player_kept",
            Self::ClubsUnread(_) => CLUBS_UNREAD,
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::SimilarName => {
                "the live squad has a player of a similar name, who may be him".to_owned()
            }
            Self::OtherName(name) => format!(
                "the live squad has {name}, of the same country, height, age and position, who may be him under another name"
            ),
            Self::JoinedUnseen(club) => format!(
                "not in the live squad; one source has him at {club}, whose squad was not seen"
            ),
            Self::OwnClubUnseen(club) => format!(
                "said to have joined {club}, whose live squad does not have him; he may be back, and the squad here is not known"
            ),
            Self::Young(age) => format!(
                "not in the live squad, but squads leave out most academy players and he is only {age}"
            ),
            Self::ClubsUnread(count) => format!(
                "not in the live squad, but he may have joined one of the {count} club(s) FotMob did not deliver"
            ),
        }
    }
}

/// Whether a skip with this reason code is worth retrying on a later run.
pub fn is_retryable_reason(reason: &str) -> bool {
    RETRYABLE_REASONS.contains(&reason)
}

/// One transfer the plan did not apply.
///
/// `relevant` is false only when both clubs confidently sit outside the
/// selected save, so real misses are not hidden among foreign-league noise.
/// Serializes with the established JSON keys (plus `retryable`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedTransfer {
    pub player_name: String,
    pub from_team: String,
    pub to_team: String,
    pub date: String,
    pub source: String,
    pub reason: String,
    pub detail: String,
    pub relevant: bool,
    pub fotmob_player_id: Option<i64>,
    pub candidates: Vec<String>,
    #[serde(default)]
    pub retryable: bool,
}

/// A resolved side touches the save: a save club, or possibly one.
fn touches_save(side: Side, club_ids: Option<&HashSet<u32>>) -> bool {
    match side {
        Side::Outside => false,
        Side::Unresolved => true,
        Side::Team(team_id) => club_ids.is_none_or(|ids| ids.contains(&team_id)),
    }
}

fn label(full_name: &str, short_name: &str) -> String {
    if full_name.is_empty() {
        short_name
    } else {
        full_name
    }
    .to_owned()
}

impl SkippedTransfer {
    /// Row for a matched event. `club_ids = None` treats every resolved side
    /// as touching the save.
    pub fn from_match(
        matched: &MatchedTransfer,
        reason: &str,
        detail: &str,
        candidates: &[String],
        club_ids: Option<&HashSet<u32>>,
    ) -> Self {
        let transfer = &matched.transfer;
        Self {
            player_name: transfer.player_name.clone(),
            from_team: label(&transfer.from_club_full_name, &transfer.from_club),
            to_team: label(&transfer.to_club_full_name, &transfer.to_club),
            date: transfer.date.clone(),
            source: transfer.sources.join(","),
            reason: reason.to_owned(),
            detail: detail.to_owned(),
            relevant: touches_save(matched.from, club_ids) || touches_save(matched.to, club_ids),
            fotmob_player_id: transfer.player_id_fotmob.filter(|&id| id > 0),
            candidates: candidates.to_vec(),
            retryable: is_retryable_reason(reason),
        }
    }

    /// Row for a live-squad move into a save club that was not planned.
    pub(super) fn snapshot(
        member: &SquadMember,
        fotmob_player_id: i64,
        source_name: &str,
        destination_name: &str,
        reason: &str,
        detail: &str,
        candidates: &[String],
    ) -> Self {
        Self {
            player_name: member.player_name.clone(),
            from_team: source_name.to_owned(),
            to_team: destination_name.to_owned(),
            date: String::new(),
            source: SNAPSHOT_SOURCE.to_owned(),
            reason: reason.to_owned(),
            detail: detail.to_owned(),
            relevant: true,
            fotmob_player_id: Some(fotmob_player_id),
            candidates: candidates.to_vec(),
            retryable: is_retryable_reason(reason),
        }
    }

    /// Row for a player missing from his club's live squad who was not
    /// released.
    pub(super) fn held_release(player_name: &str, club: &str, held: HeldRelease) -> Self {
        Self {
            player_name: player_name.to_owned(),
            from_team: club.to_owned(),
            to_team: "Free Agent".to_owned(),
            date: String::new(),
            source: SNAPSHOT_SOURCE.to_owned(),
            reason: held.reason().to_owned(),
            detail: held.detail(),
            relevant: true,
            fotmob_player_id: None,
            candidates: Vec::new(),
            retryable: is_retryable_reason(held.reason()),
        }
    }
}

/// Provider events that were never applied because of their date.
///
/// `saves = None` marks every row relevant.
pub fn pending_skipped(
    pending: &[Transfer],
    saves: Option<&SaveClubs<'_>>,
    today: NaiveDate,
) -> Vec<SkippedTransfer> {
    pending
        .iter()
        .map(|transfer| {
            let parsed = parse_iso_datetime(&transfer.date);
            let (reason, detail) = match parsed {
                None => (
                    "undated_in_window",
                    "Provider gives no date inside the bounded scrape window".to_owned(),
                ),
                Some(when) if when.date_naive() > today => (
                    NOT_YET_EFFECTIVE,
                    format!("Effective {}; applied once it starts", when.date_naive()),
                ),
                Some(_) => (
                    "outside_scrape_window",
                    "Dated outside this run's scrape window".to_owned(),
                ),
            };
            SkippedTransfer {
                player_name: transfer.player_name.clone(),
                from_team: label(&transfer.from_club_full_name, &transfer.from_club),
                to_team: label(&transfer.to_club_full_name, &transfer.to_club),
                date: transfer.date.clone(),
                source: transfer.sources.join(","),
                reason: reason.to_owned(),
                detail,
                relevant: saves.is_none_or(|saves| saves.touches_save(transfer)),
                fotmob_player_id: transfer.player_id_fotmob.filter(|&id| id > 0),
                candidates: Vec::new(),
                retryable: is_retryable_reason(reason),
            }
        })
        .collect()
}

/// Save-relevant rows first, then by reason and date (stable).
pub fn sort_skipped(rows: &mut [SkippedTransfer]) {
    rows.sort_by(|a, b| (!a.relevant, &a.reason, &a.date).cmp(&(!b.relevant, &b.reason, &b.date)));
}
