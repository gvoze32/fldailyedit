//! Helpers for tests that read local recorded data (`testdata/`, not in the
//! repository). Absent data skips the test with a note; present-but-broken
//! data still fails loudly.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::fotmob::page::rendered;
use crate::http::{BoxFuture, ReplayTransport, Request, Response, Transport, TransportError};

/// Replays recordings from when FotMob's JSON API was open: a request for a
/// club or league page gets the recorded API answer the way today's page
/// embeds the same data.
pub(crate) struct RecordedPages(ReplayTransport);

impl RecordedPages {
    pub(crate) fn open(cassette: &Path) -> Self {
        Self(ReplayTransport::from_path(cassette).unwrap())
    }

    /// The recorded API address of a page, and the club it is about.
    fn recorded(url: &str) -> Option<(String, Option<String>)> {
        let path = url.strip_prefix("https://www.fotmob.com/")?;
        let parts: Vec<&str> = path.split('/').collect();
        let api = "https://www.fotmob.com/api/data";
        match parts.as_slice() {
            ["teams", id, "squad", ..] => {
                Some((format!("{api}/teams?id={id}"), Some(format!("team-{id}"))))
            }
            ["leagues", id, "overview", ..] => {
                Some((format!("{api}/leagues?id={id}&ccode3=GBR"), None))
            }
            _ => None,
        }
    }

    /// `text` with every recorded API link as the page link used today.
    pub(crate) fn links(text: &str) -> String {
        static TEAM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"https://www\.fotmob\.com/api/data/teams\?id=(\d+)").unwrap()
        });
        static LEAGUE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"https://www\.fotmob\.com/api/data/leagues\?id=(\d+)&ccode3=GBR").unwrap()
        });
        let text = TEAM.replace_all(text, "https://www.fotmob.com/teams/$1/squad");
        LEAGUE
            .replace_all(&text, "https://www.fotmob.com/leagues/$1/overview")
            .into_owned()
    }
}

impl Transport for RecordedPages {
    fn execute<'a>(
        &'a self,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let Some((url, club)) = Self::recorded(&request.url) else {
                return self.0.execute(request).await;
            };
            let recorded = Request {
                url,
                ..request.clone()
            };
            let mut response = self.0.execute(&recorded).await?;
            if response.status == 200 {
                let data = response.json().expect("recorded API answers are JSON");
                response.body = rendered(&match club {
                    Some(key) => serde_json::json!({"fallback": {key: data}}),
                    None => data,
                })
                .into_bytes();
            }
            Ok(response)
        })
    }
}

fn testdata_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata")
}

/// `testdata/<rel>` if it exists; otherwise prints a skip note and returns `None`.
pub(crate) fn testdata_path(rel: &str) -> Option<PathBuf> {
    let path = testdata_root().join(rel);
    if path.exists() {
        return Some(path);
    }
    let thread = std::thread::current();
    eprintln!(
        "skipping {}: testdata/{rel} not present",
        thread.name().unwrap_or("test")
    );
    None
}

/// The text of `testdata/<rel>`, or `None` (with a skip note) when absent.
pub(crate) fn read_fixture_text(rel: &str) -> Option<String> {
    let path = testdata_path(rel)?;
    Some(std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{rel}: {error}")))
}

/// The JSON in the gzip file `testdata/<rel>`, or `None` (with a skip note) when absent.
pub(crate) fn read_gz_json(rel: &str) -> Option<serde_json::Value> {
    use std::io::Read;
    let path = testdata_path(rel)?;
    let file = std::fs::File::open(&path).unwrap_or_else(|error| panic!("{rel}: {error}"));
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .unwrap_or_else(|error| panic!("gunzip {rel}: {error}"));
    Some(serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {rel}: {error}")))
}
