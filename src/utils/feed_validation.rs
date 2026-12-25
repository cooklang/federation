// Feed validation utilities

use crate::error::{Error, Result};
use crate::utils::validation::validate_url;
use crate::utils::{run_blocking, safe_feed, safe_http};
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::info;

/// Largest feed read, the default of the crawler's `MAX_FEED_SIZE`.
const MAX_FEED_BYTES: usize = 5_242_880;

/// The answer whenever no connection is made. The reason goes to the log only:
/// whether a host name is unknown, down or internal is nothing to tell visitors.
const UNREACHABLE: &str =
    "The feed could not be fetched: check the address, and that it can be reached from the internet";

/// Feeds parsed at the same time: a parsed feed takes many times its size.
static PARSES: Semaphore = Semaphore::const_new(2);

/// Information about a validated feed
#[derive(Debug, Clone)]
pub struct FeedInfo {
    pub title: String,
    pub feed_type: String,
    pub entry_count: usize,
    pub sample_entries: Vec<String>,
}

/// Validate a feed URL by fetching and parsing it
pub async fn validate_feed_url(url: &str) -> Result<FeedInfo> {
    // First validate the URL format and security
    validate_url(url)?;

    fetch_feed_info(url).await
}

/// Fetch and parse a feed whose URL has already passed `validate_url`.
async fn fetch_feed_info(url: &str) -> Result<FeedInfo> {
    // Fetch the feed
    let client = safe_http::client_builder()
        .user_agent("Cooklang-Federation-Validator/1.0")
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(Error::Http)?;

    let response = client.get(url).send().await.map_err(|e| {
        info!(
            "Validation could not fetch {}: {}",
            url,
            safe_http::into_error(e)
        );
        Error::Validation(UNREACHABLE.to_string())
    })?;

    if !response.status().is_success() {
        return Err(Error::FeedParse(format!(
            "HTTP error: {}",
            response.status()
        )));
    }

    let content = safe_http::read_text(response, MAX_FEED_BYTES).await?;

    // Parse the feed
    let _turn = PARSES
        .acquire()
        .await
        .map_err(|e| Error::Internal(format!("Validation closed: {e}")))?;
    let feed = run_blocking(move || safe_feed::parse(&content)).await??;

    // Determine feed type
    let feed_type = match feed.feed_type {
        feed_rs::model::FeedType::Atom => "Atom".to_string(),
        feed_rs::model::FeedType::RSS0 => "RSS 0.x".to_string(),
        feed_rs::model::FeedType::RSS1 => "RSS 1.0".to_string(),
        feed_rs::model::FeedType::RSS2 => "RSS 2.0".to_string(),
        feed_rs::model::FeedType::JSON => "JSON Feed".to_string(),
    };

    // Extract title
    let title = feed
        .title
        .map(|t| t.content)
        .unwrap_or_else(|| "Untitled Feed".to_string());

    // Get entry count and sample titles
    let entry_count = feed.entries.len();
    let sample_entries: Vec<String> = feed
        .entries
        .iter()
        .take(3)
        .filter_map(|e| e.title.as_ref().map(|t| t.content.clone()))
        .collect();

    Ok(FeedInfo {
        title,
        feed_type,
        entry_count,
        sample_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_validate_feed_url_invalid_url() {
        let result = validate_feed_url("not-a-url").await;
        assert!(result.is_err());
    }

    const INTERNAL_FEED: &str =
        "<rss version=\"2.0\"><channel><title>internal</title></channel></rss>";

    #[tokio::test]
    async fn refuses_a_host_name_that_resolves_to_loopback() {
        let mut internal = mockito::Server::new_async().await;
        let feed = internal
            .mock("GET", "/feed.xml")
            .with_body(INTERNAL_FEED)
            .expect(0)
            .create_async()
            .await;

        let port = internal.socket_address().port();
        let result = fetch_feed_info(&format!("http://localhost:{port}/feed.xml")).await;

        assert!(result.is_err(), "read an internal feed: {result:?}");
        feed.assert_async().await;
    }

    #[tokio::test]
    async fn the_answer_does_not_tell_whether_a_host_is_internal() {
        let internal = mockito::Server::new_async().await;
        let mut outside = mockito::Server::new_async().await;
        outside
            .mock("GET", "/feed.xml")
            .with_status(302)
            .with_header("location", &format!("{}/feed.xml", internal.url()))
            .create_async()
            .await;
        let port = internal.socket_address().port();

        for url in [
            format!("http://localhost:{port}/feed.xml"),
            "http://no-such-host.invalid/feed.xml".to_string(),
            "http://127.0.0.1:1/feed.xml".to_string(),
            format!("{}/feed.xml", outside.url()),
        ] {
            let error = fetch_feed_info(&url).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Validation error: {UNREACHABLE}")
            );
        }
    }

    #[tokio::test]
    async fn refuses_a_redirect_to_a_loopback_address() {
        let mut internal = mockito::Server::new_async().await;
        let feed = internal
            .mock("GET", "/feed.xml")
            .with_body(INTERNAL_FEED)
            .expect(0)
            .create_async()
            .await;

        let mut outside = mockito::Server::new_async().await;
        outside
            .mock("GET", "/feed.xml")
            .with_status(302)
            .with_header("location", &format!("{}/feed.xml", internal.url()))
            .create_async()
            .await;

        let result = fetch_feed_info(&format!("{}/feed.xml", outside.url())).await;

        assert!(result.is_err(), "followed a redirect inwards: {result:?}");
        feed.assert_async().await;
    }

    #[tokio::test]
    async fn test_validate_feed_url_localhost_blocked() {
        let result = validate_feed_url("http://localhost/feed.xml").await;
        assert!(result.is_err());
    }
}
