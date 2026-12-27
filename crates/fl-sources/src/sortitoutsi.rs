//! Fast, moderated transfer signals from Sortitoutsi's public activity page
//! (via the Jina reader).

use std::sync::LazyLock;
use std::time::Duration;

use chrono::NaiveDate;
use regex::Regex;

use crate::dates::{SinceDate, parse_iso_date};
use crate::http::{HttpClient, Request, RetryPolicy};
use crate::model::{Transfer, TransferType, VerificationStatus};
use crate::supplemental::{SourceError, clean, parse_day_month_year, parse_ymd, strip_ordinals};

/// Reader URL (note the plain `http://` target).
pub const SORTITOUTSI_READER_URL: &str =
    "https://r.jina.ai/http://sortitoutsi.net/football-manager-data-update";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEADERS: [(&str, &str); 2] = [
    (
        "User-Agent",
        "fldailyedit/0.1 (PES transfer updater; contact via project repository)",
    ),
    ("Accept", "text/html, text/markdown;q=0.9, */*;q=0.5"),
];

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static sortitoutsi pattern")
}

static STATUS: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"(?m)^\s*(Enabled|Pending|Disabled|Unconfirmed|Wrong Proof|Duplicate|Spam)\s*$")
});
static PERSON_LINK: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"\[([^\[\]]+?)\]\(https?://sortitoutsi\.net/football-manager-data-update/person/(\d+)(?:\s+"[^"]*")?\)"#,
    )
});
static TEAM_LINK: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"\[([^\[\]]+?)\]\(https?://sortitoutsi\.net/football-manager-data-update/team/(\d+)(?:\s+"[^"]*")?\)"#,
    )
});
static SUBMISSION: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"\[([^\]]+)\]\((https?://sortitoutsi\.net/football-manager-data-update/submission/\d+)\)",
    )
});
static PROOF: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)\[Proof \([^\]]+\)\]\((https?://[^)]+)\)"));
static STARTING_ON: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)starting on (\d{1,2}(?:st|nd|rd|th)? [A-Za-z]+ \d{4})"));
static SUBMISSION_STAMP: LazyLock<Regex> = LazyLock::new(|| compile(r"^(\d{1,2} [A-Za-z]+ \d{4})"));
static RELEASED_FREE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?s)\bReleased\b.+? on a free transfer"));
/// One changed field: `<field> is now **<new value>**<former value>`.
static CHANGE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?m)^[ \t]*([A-Z][A-Za-z ()]*?) is now \*\*(.*?)\*\*"));

fn parse_human_date(value: &str) -> Option<NaiveDate> {
    let text = strip_ordinals(&clean(value));
    parse_day_month_year(&text, true)
        .or_else(|| parse_day_month_year(&text, false))
        .or_else(|| parse_ymd(&text))
}

/// The new value of a field in a submission that lists its changes. The former
/// value follows the bold text, so it is never mistaken for the new one.
fn new_value<'a>(block: &'a str, field: &str) -> Option<&'a str> {
    CHANGE
        .captures_iter(block)
        .find(|change| &change[1] == field)
        .and_then(|change| change.get(2))
        .map(|value| value.as_str().trim())
}

/// A club named by a changed field; `None` for "Not set".
fn new_club<'a>(block: &'a str, field: &str) -> Option<&'a str> {
    TEAM_LINK
        .captures(new_value(block, field)?)
        .and_then(|team| team.get(1))
        .map(|name| name.as_str().trim())
}

/// What a submission says happened to the player.
struct Signal {
    kind: TransferType,
    to_club: String,
    /// The day it takes effect, when the submission states one.
    effective: Option<NaiveDate>,
}

/// A submission as a list of changed fields.
fn listed_signal(block: &str) -> Option<Signal> {
    let on = |field: &str| new_value(block, field).and_then(parse_human_date);
    if let Some(club) = new_club(block, "Loan To Team") {
        return Some(Signal {
            kind: TransferType::Loan,
            to_club: club.to_owned(),
            effective: on("Loan Start Date"),
        });
    }
    if let Some(club) = new_club(block, "Team Contracted To") {
        return Some(Signal {
            kind: TransferType::Transfer,
            to_club: club.to_owned(),
            effective: on("Date Joined Club"),
        });
    }
    (new_value(block, "Team Contracted To") == Some("Not set")).then(|| Signal {
        kind: TransferType::FreeTransfer,
        to_club: "Free Agent".to_owned(),
        effective: None,
    })
}

/// A submission as a sentence, the way the site wrote them until 2026.
fn sentence_signal(block: &str) -> Option<Signal> {
    let kind = if block.contains(" is now on loan to ") {
        TransferType::Loan
    } else if block.contains(" has been transferred to ") {
        TransferType::Transfer
    } else if RELEASED_FREE.is_match(block) {
        TransferType::FreeTransfer
    } else {
        return None;
    };
    let to_club = match kind {
        TransferType::FreeTransfer => "Free Agent".to_owned(),
        _ => TEAM_LINK.captures(block)?[1].trim().to_owned(),
    };
    Some(Signal {
        kind,
        to_club,
        effective: STARTING_ON
            .captures(block)
            .and_then(|date| parse_human_date(&date[1])),
    })
}

/// Whether the page shows submissions in a wording [`parse_sortitoutsi_markdown`]
/// knows. The site shows its newest submissions of any kind, so a page without
/// a single one has changed its layout (or is no longer that page).
fn has_known_submissions(markdown: &str) -> bool {
    markdown
        .find("Recent Submissions")
        .map(|start| &markdown[start..])
        .is_some_and(|section| {
            SUBMISSION.is_match(section)
                && (CHANGE.is_match(section)
                    || section.contains(" has been transferred to ")
                    || section.contains(" is now on loan to ")
                    || RELEASED_FREE.is_match(section))
        })
}

fn submission_date(submission_label: &str) -> Option<NaiveDate> {
    parse_human_date(&SUBMISSION_STAMP.captures(submission_label)?[1])
}

/// Parse only moderated `Enabled` transfer/loan submissions that carry a
/// submission link and proof.
pub fn parse_sortitoutsi_markdown(
    markdown: &str,
    start_date: Option<NaiveDate>,
    end_date: Option<NaiveDate>,
) -> Vec<Transfer> {
    let Some(marker_index) = markdown.find("Recent Submissions") else {
        return Vec::new();
    };
    let section = &markdown[marker_index..];
    let statuses: Vec<_> = STATUS.captures_iter(section).collect();
    let mut transfers = Vec::new();

    for (index, status) in statuses.iter().enumerate() {
        if &status[1] != "Enabled" {
            continue;
        }
        let whole = status.get(0).expect("group 0 always matches");
        let block_end = statuses.get(index + 1).map_or(section.len(), |next| {
            next.get(0).expect("group 0 always matches").start()
        });
        let block = &section[whole.end()..block_end];
        let Some(person) = PERSON_LINK.captures(block) else {
            continue;
        };
        let (Some(submission), Some(proof)) = (SUBMISSION.captures(block), PROOF.captures(block))
        else {
            // Enabled without traceable evidence is a human hint, not safe
            // enough for an automated roster mutation.
            continue;
        };

        let Some(signal) = listed_signal(block).or_else(|| sentence_signal(block)) else {
            continue;
        };
        let Some(event_date) = signal.effective.or_else(|| submission_date(&submission[1])) else {
            continue;
        };
        if start_date.is_some_and(|start| event_date < start)
            || end_date.is_some_and(|end| event_date > end)
        {
            continue;
        }

        let Ok(player_id) = person[2].parse::<i64>() else {
            continue;
        };
        transfers.push(Transfer {
            player_name: person[1].trim().to_owned(),
            from_club: String::new(),
            to_club: signal.to_club,
            date: event_date.format("%Y-%m-%d").to_string(),
            transfer_type: signal.kind,
            is_loan: signal.kind == TransferType::Loan,
            sources: vec!["sortitoutsi".to_owned()],
            source_urls: vec![submission[2].to_owned()],
            proof_urls: vec![proof[1].to_owned()],
            player_id_sortitoutsi: Some(player_id),
            verification_status: VerificationStatus::Enabled,
            infer_from_current_roster: signal.effective.is_some(),
            ..Transfer::default()
        });
    }
    transfers
}

/// Fetch the latest enabled signals. The window is only bounded by
/// `since` (lower) and `today` (upper).
///
/// An unparseable `since` text means "no lower bound". A page without
/// submissions the parser can read is an error, not an empty result.
pub async fn fetch_sortitoutsi_transfers(
    client: &HttpClient,
    since: Option<&SinceDate>,
    today: NaiveDate,
) -> Result<Vec<Transfer>, SourceError> {
    let start_date = match since {
        Some(SinceDate::Date(date)) => Some(*date),
        Some(SinceDate::Text(text)) => parse_iso_date(text),
        None => None,
    };
    // Sortitoutsi rejects non-browser clients; the public reader endpoint
    // keeps moderation labels, proof links and submission URLs.
    let request = Request::get(SORTITOUTSI_READER_URL)
        .headers(HEADERS)
        .timeout(REQUEST_TIMEOUT);
    let response = client.execute(&request, &RetryPolicy::NONE).await?;
    if response.status != 200 {
        return Err(SourceError::Unavailable(format!(
            "HTTP {}",
            response.status
        )));
    }
    let page = response.text();
    if !has_known_submissions(&page) {
        return Err(SourceError::Unavailable(
            "its page no longer lists submissions the app can read".into(),
        ));
    }
    let transfers = parse_sortitoutsi_markdown(&page, start_date, Some(today));
    tracing::info!(
        found = transfers.len(),
        "Sortitoutsi enabled transfer signals"
    );
    Ok(transfers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: &str = "https://sortitoutsi.net/football-manager-data-update";

    fn person(id: u32, name: &str) -> String {
        format!("[{name}]({SITE}/person/{id} \"{name} - Football Manager Data Update Changes\")")
    }

    fn club(id: u32, name: &str) -> String {
        format!(
            "![Image 5: {name}](https://cdn.example/club_small_{id}.png)[{name}]({SITE}/team/{id} \
             \"{name} - Football Manager Data Update Changes\")"
        )
    }

    /// One submission the way the site has listed them since December 2026.
    fn submission(status: &str, id: u32, name: &str, changes: &[String]) -> String {
        format!(
            " {status} \n##### [![Image 4: {name}](https://cdn.example/{id}.png) {name}]({SITE}/person/{id})\n\n\
             [24 Dec 2026 18:37:49]({SITE}/submission/{id})\n\n\
             {} changes to ![Image 4: {name}](https://cdn.example/{id}.png){}\n\n{}\n\n\
             [Proof (x.com)](https://x.com/club/status/{id})\n\n",
            changes.len(),
            person(id, name),
            changes.join("\n\n"),
        )
    }

    fn page(submissions: &[String]) -> String {
        format!(
            "# Data Update\n\n### Recent Submissions\n\n{}",
            submissions.concat()
        )
    }

    fn routes(markdown: &str) -> Vec<(String, TransferType, String, String, bool)> {
        parse_sortitoutsi_markdown(markdown, None, None)
            .into_iter()
            .map(|t| {
                assert_eq!(t.is_loan, t.transfer_type == TransferType::Loan);
                assert!(t.from_club.is_empty(), "the former club is not evidence");
                (
                    t.player_name,
                    t.transfer_type,
                    t.to_club,
                    t.date,
                    t.infer_from_current_roster,
                )
            })
            .collect()
    }

    #[test]
    fn listed_changes_give_the_new_club_and_never_the_former_one() {
        let set = |field: &str, new: &str, old: &str| format!("{field} is now **{new}**{old}");
        let markdown = page(&[
            submission(
                "Enabled",
                1,
                "Signed Player",
                &[
                    set(
                        "Team Contracted To",
                        &club(10, "New FC"),
                        &club(11, "Old FC"),
                    ),
                    set("Date Joined Club", "21st December 2026", " 22nd July 2025"),
                    set("Wage (per week)", "£100", " £90"),
                ],
            ),
            submission(
                "Enabled",
                2,
                "Loaned Player",
                &[
                    set("Loan To Team", &club(12, "Loan FC"), ""),
                    set("Loan Start Date", "20th December 2026", ""),
                    set("Loan End Date", "31st May 2027", ""),
                ],
            ),
            submission(
                "Enabled",
                3,
                "Freed Player",
                &[
                    set("Team Contracted To", "Not set", &club(11, "Old FC")),
                    set("Date Joined Club", "Not set", " 15th September 2025"),
                ],
            ),
            submission(
                "Enabled",
                4,
                "Recalled Player",
                &[
                    set("Loan To Team", "Not set", &club(12, "Loan FC")),
                    set("Loan Start Date", "Not set", " 23rd September 2026"),
                ],
            ),
            submission(
                "Pending",
                5,
                "Rumoured Player",
                &[set("Team Contracted To", &club(10, "New FC"), "")],
            ),
            submission(
                "Enabled",
                6,
                "Renumbered Player",
                &[set("Squad Number", "9", " 7")],
            ),
        ]);
        let row = |name: &str, kind, to: &str, date: &str, dated: bool| {
            (name.to_owned(), kind, to.to_owned(), date.to_owned(), dated)
        };
        assert_eq!(
            routes(&markdown),
            [
                row(
                    "Signed Player",
                    TransferType::Transfer,
                    "New FC",
                    "2026-12-21",
                    true
                ),
                row(
                    "Loaned Player",
                    TransferType::Loan,
                    "Loan FC",
                    "2026-12-20",
                    true
                ),
                row(
                    "Freed Player",
                    TransferType::FreeTransfer,
                    "Free Agent",
                    "2026-12-24",
                    false
                ),
            ]
        );
    }
}
