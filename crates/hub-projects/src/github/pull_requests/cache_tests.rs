use std::cell::Cell;
use std::future::pending;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{DetailCache, MAX, TTL, View, Viewer};
use crate::github::pull_requests::PrReadError;

const VIEW: View = View::Detail;

fn diff(page: u32) -> View {
    View::Diff { commit: None, page }
}

fn mine(token: &str) -> View {
    View::DetailViewer(Viewer::of(token))
}

/// Reads `view` of pull request #1 and returns its value and whether it came from GitHub.
async fn read(cache: &DetailCache, view: View) -> (Value, bool) {
    let fetched = Cell::new(false);
    let value = cache
        .read(1, 1, view, async || {
            fetched.set(true);
            Ok(json!("read"))
        })
        .await
        .unwrap();
    (value, fetched.get())
}

#[tokio::test(start_paused = true)]
async fn a_failure_answers_only_the_readers_that_waited_for_it() {
    let cache = DetailCache::default();
    let fetches = Cell::new(0);
    let limited = || {
        cache.read(1, 1, VIEW, async || {
            fetches.set(fetches.get() + 1);
            tokio::task::yield_now().await;
            Err(PrReadError::RateLimited(None))
        })
    };
    let (first, second) = tokio::join!(limited(), limited());
    assert!(matches!(first, Err(PrReadError::RateLimited(None))));
    assert!(matches!(second, Err(PrReadError::RateLimited(None))));
    assert_eq!(fetches.get(), 1);
    assert!(read(&cache, VIEW).await.1);
    assert!(!read(&cache, VIEW).await.1);
    tokio::time::advance(TTL).await;
    assert!(read(&cache, VIEW).await.1);
}

#[tokio::test(start_paused = true)]
async fn a_waiting_reader_takes_over_from_one_that_left() {
    let cache = DetailCache::default();
    let leaving = tokio::time::timeout(TTL, cache.read(1, 1, VIEW, pending));
    let (left, (_, fetched)) = tokio::join!(leaving, read(&cache, VIEW));
    assert!(left.is_err() && fetched);
}

#[tokio::test(start_paused = true)]
async fn overlays_never_push_out_a_shared_view() {
    let cache = DetailCache::default();
    let started = Instant::now();
    read(&cache, VIEW).await;
    for viewer in 0..=MAX {
        read(&cache, mine(&viewer.to_string())).await;
    }
    assert!(!read(&cache, VIEW).await.1);
    assert!(!read(&cache, mine(&MAX.to_string())).await.1);
    assert_eq!(cache.flights().len(), MAX + 1);
    for page in 1..=MAX {
        read(&cache, diff(page.try_into().unwrap())).await;
    }
    assert_eq!(cache.flights().len(), 2 * MAX);
    assert_eq!(started, Instant::now());
}
