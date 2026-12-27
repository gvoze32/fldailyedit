//! Network smoke tests (ignored by default) over the live transport. They
//! show whether FotMob's pages still carry the data the app reads.
//!
//!     cargo test -p fl-sources live_fotmob -- --ignored --nocapture

use std::collections::HashMap;

use chrono::Utc;

use crate::fotmob::{ClubsRequest, FotmobOptions, FotmobScraper};
use crate::http::{HttpClient, Request};
use crate::leagues::fetch_leagues_teams;

/// Two clubs, one with and one without its slug, and one league.
#[tokio::test]
#[ignore = "needs network access"]
async fn live_fotmob_pages() {
    let client = HttpClient::live().expect("rustls client");
    let scraper = FotmobScraper::new(
        client.clone(),
        FotmobOptions {
            team_slugs: HashMap::from([(9825, "arsenal".to_owned())]),
            ..FotmobOptions::default()
        },
    );
    let clubs = scraper
        .fetch_clubs(&[9825, 8455], &ClubsRequest::default(), Utc::now(), None)
        .await
        .expect("club pages");
    for snapshot in &clubs.squad_snapshots {
        eprintln!(
            "{}: {} players, league {:?}, formation {:?}",
            snapshot.club_name,
            snapshot.members.len(),
            snapshot.primary_league_id,
            snapshot.formation
        );
    }
    eprintln!(
        "{} transfers, {} shirt numbers, {} captains",
        clubs.transfers.len(),
        clubs.roster_updates.len(),
        clubs.captain_updates.len()
    );
    assert_eq!(clubs.squad_snapshots.len(), 2);
    assert!(clubs.roster_updates.len() > 30);
    assert_eq!(clubs.club_pages.len(), 2);
    for page in &clubs.club_pages {
        assert!(!page.women && !page.country.is_empty(), "{page:?}");
        let league = page.league().expect("a league");
        assert!(
            page.tables
                .iter()
                .any(|table| table.league_id == league.league_id
                    && table.teams.iter().any(|team| team.0 == page.team_id_fotmob)),
            "{} is not in the table of its own league",
            page.name
        );
    }

    let league = fetch_leagues_teams(&client, &[47]).await.remove(0);
    let league = league.expect("league page");
    eprintln!("{} {}: {:?}", league.name, league.season, league.teams);
    assert_eq!(league.teams.len(), 20);
}

/// Live crawl of the FotMob team sitemaps, compared with the recorded
/// catalog (local `testdata/fotmob_teams.json`, not in the repository; skipped
/// when absent). Prints request count, duration and
/// the id/name differences (`--nocapture`).
///
///     cargo test -p fl-sources live_team_index -- --ignored --nocapture
#[tokio::test]
#[ignore = "needs network access"]
async fn live_team_index() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::http::{BoxFuture, LiveTransport, Response, Transport, TransportError};
    use crate::team_index::{crawl, parse_catalog};
    use crate::test_support::read_fixture_text;

    struct Counting {
        inner: LiveTransport,
        requests: AtomicUsize,
    }
    impl Transport for Counting {
        fn execute<'a>(
            &'a self,
            request: &'a Request,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.execute(request)
        }
    }
    let Some(recorded_text) = read_fixture_text("fotmob_teams.json") else {
        return;
    };
    let transport = Arc::new(Counting {
        inner: LiveTransport::new().expect("rustls client"),
        requests: AtomicUsize::new(0),
    });
    let client = HttpClient::builder()
        .transport(transport.clone())
        .build()
        .expect("client");
    let started = std::time::Instant::now();
    let live = crawl(&client, &mut |done, total| {
        eprintln!("sitemap {done}/{total}")
    })
    .await
    .expect("live crawl");
    eprintln!(
        "crawled {} teams with {} requests in {:.1}s",
        live.len(),
        transport.requests.load(Ordering::SeqCst),
        started.elapsed().as_secs_f64()
    );

    let recorded: BTreeMap<i64, _> = parse_catalog(&recorded_text)
        .expect("recorded catalog parses")
        .into_iter()
        .map(|team| (team.fotmob_id, team))
        .collect();
    let live: BTreeMap<i64, _> = live
        .into_iter()
        .map(|team| (team.fotmob_id, team))
        .collect();
    let added: Vec<_> = live
        .keys()
        .filter(|id| !recorded.contains_key(id))
        .collect();
    let removed: Vec<_> = recorded
        .keys()
        .filter(|id| !live.contains_key(id))
        .collect();
    let renamed: Vec<_> = live
        .iter()
        .filter_map(|(id, team)| {
            let old = recorded.get(id)?;
            (old.slug != team.slug).then(|| format!("{id}: {} -> {}", old.slug, team.slug))
        })
        .collect();
    eprintln!(
        "recorded {} / live {}: {} added, {} removed, {} slug changes",
        recorded.len(),
        live.len(),
        added.len(),
        removed.len(),
        renamed.len()
    );
    eprintln!("added (first 20): {:?}", &added[..added.len().min(20)]);
    eprintln!(
        "removed (first 20): {:?}",
        &removed[..removed.len().min(20)]
    );
    eprintln!(
        "renamed (first 20): {:?}",
        &renamed[..renamed.len().min(20)]
    );
    assert!(live.len() > 5000);
}
