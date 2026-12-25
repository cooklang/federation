use crate::error::{Error, Result};
use crate::utils::safe_http;
use reqwest::{header, Client, Response, StatusCode};
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, warn};

/// HTTP fetcher with retry logic and rate limiting.
///
/// Host names and redirects are guarded against internal destinations by
/// [`safe_http`]. A URL whose host is an IP literal is not, so callers must
/// pass URLs from outside through `validate_url` first.
pub struct Fetcher {
    client: Client,
    max_retries: u32,
    initial_backoff: Duration,
    max_feed_size: usize,
}

#[derive(Debug)]
pub struct FetchResult {
    pub content: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
}

/// Outcome of a conditional fetch.
///
/// A 304 is the expected, healthy answer when our cached validators are still
/// current - it is not an error, and callers must not treat it as one.
#[derive(Debug)]
pub enum FetchOutcome {
    Fetched(FetchResult),
    NotModified,
}

impl Fetcher {
    pub fn new(user_agent: String, max_feed_size: usize) -> Result<Self> {
        let client = safe_http::client_builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(Error::Http)?;

        Ok(Self {
            client,
            max_retries: 3,
            initial_backoff: Duration::from_secs(1),
            max_feed_size,
        })
    }

    /// Fetch a URL unconditionally, with retry logic and exponential backoff
    pub async fn fetch(&self, url: &str) -> Result<FetchResult> {
        match self.fetch_with_conditions(url, None, None).await? {
            FetchOutcome::Fetched(result) => Ok(result),
            // No validators were sent, so a 304 here means the server is broken.
            FetchOutcome::NotModified => Err(Error::FeedParse(
                "server returned 304 to an unconditional request".to_string(),
            )),
        }
    }

    /// Fetch a URL with conditional request headers (ETag, Last-Modified)
    pub async fn fetch_with_conditions(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome> {
        self.fetch_with_limit(url, etag, last_modified, self.max_feed_size)
            .await
    }

    /// Like [`Fetcher::fetch_with_conditions`], but refuses a body larger than
    /// `max_size` bytes instead of one larger than the maximum feed size.
    pub async fn fetch_with_limit(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        max_size: usize,
    ) -> Result<FetchOutcome> {
        let mut retries = 0;
        let mut backoff = self.initial_backoff;

        loop {
            match self.fetch_once(url, etag, last_modified, max_size).await {
                Ok(outcome) => return Ok(outcome),
                Err(e) if retries < self.max_retries && Self::is_retryable(&e) => {
                    retries += 1;
                    warn!(
                        "Fetch failed (attempt {}/{}): {}. Retrying in {:?}",
                        retries, self.max_retries, e, backoff
                    );
                    sleep(backoff).await;
                    backoff *= 2; // Exponential backoff
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn fetch_once(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        max_size: usize,
    ) -> Result<FetchOutcome> {
        debug!("Fetching: {}", url);

        let mut request = self.client.get(url);

        // Add conditional request headers
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }

        if let Some(last_modified) = last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, last_modified);
        }

        // A refusal by the SSRF guards becomes a validation error, which is
        // not retried: asking again would only be refused again.
        let response = request.send().await.map_err(safe_http::into_error)?;

        // 304 means our cached copy is still current - a success, not a failure
        if response.status() == StatusCode::NOT_MODIFIED {
            debug!("Not modified: {}", url);
            return Ok(FetchOutcome::NotModified);
        }

        // Check for success status
        if !response.status().is_success() {
            return Err(Error::FeedParse(format!("HTTP {}", response.status())));
        }

        // Extract headers before consuming response
        let new_etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let new_last_modified = response
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        // Validate content type for feeds (allow text/xml, application/xml, application/atom+xml, application/rss+xml)
        // Also allow text/plain for .cook files and no content-type (some servers don't set it)
        if let Some(ref ct) = content_type {
            let ct_lower = ct.to_lowercase();
            let valid_types = [
                "text/xml",
                "application/xml",
                "application/atom+xml",
                "application/rss+xml",
                "text/plain",
                "text/html", // Some feeds are served as HTML
            ];

            if !valid_types
                .iter()
                .any(|&valid_type| ct_lower.starts_with(valid_type))
            {
                warn!("Unexpected content type: {} for {}", ct, url);
                // Don't fail, just warn - some servers return incorrect content types
            }
        }

        // Check content length
        if let Some(content_length) = response.content_length() {
            if content_length > max_size as u64 {
                return Err(Error::Validation(format!(
                    "Feed size {} exceeds maximum {}",
                    content_length, max_size
                )));
            }
        }

        // Read response body with size limit
        let content = self.read_with_limit(response, max_size).await?;

        Ok(FetchOutcome::Fetched(FetchResult {
            content,
            etag: new_etag,
            last_modified: new_last_modified,
            content_type,
        }))
    }

    /// Read the body chunk by chunk and give up as soon as it passes the limit.
    ///
    /// A chunked response announces no length, so the limit has to hold while
    /// the body arrives: a server may send for as long as the timeout allows.
    async fn read_with_limit(&self, mut response: Response, max_size: usize) -> Result<String> {
        let url = response.url().clone();
        let mut bytes = Vec::new();

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.with_url(url.clone()))?
        {
            if chunk.len() > max_size - bytes.len() {
                return Err(Error::Validation(format!(
                    "Feed size exceeds maximum {}",
                    max_size
                )));
            }
            bytes.extend_from_slice(&chunk);
        }

        let content = String::from_utf8(bytes)
            .map_err(|e| Error::FeedParse(format!("Invalid UTF-8 in response: {e}")))?;

        Ok(content)
    }

    fn is_retryable(error: &Error) -> bool {
        match error {
            Error::Http(e) => {
                // Retry on network errors, timeouts, server errors
                e.is_timeout() || e.is_connect() || e.is_request()
            }
            _ => false,
        }
    }
}

/// Format a timestamp as an HTTP-date (IMF-fixdate), the only format a server is
/// required to accept in `If-Modified-Since` (RFC 9110 5.6.7). Neither
/// `to_rfc3339` nor chrono's `to_rfc2822` produces it: the latter renders the
/// zone as `+0000` instead of `GMT`.
pub fn http_date(dt: &chrono::DateTime<chrono::Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Rate limiter for respecting crawl delays
pub struct RateLimiter {
    delay: Duration,
    last_request: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}

impl RateLimiter {
    pub fn new(requests_per_second: u64) -> Self {
        let delay = Duration::from_millis(1000 / requests_per_second.max(1));
        Self {
            delay,
            last_request: tokio::sync::Mutex::new(None),
        }
    }

    /// Wait if necessary to respect rate limit
    pub async fn wait(&self) {
        // Calculate wait time inside lock scope, then release lock before sleeping
        let wait_time = {
            let last = self.last_request.lock().await;

            if let Some(last_time) = *last {
                let elapsed = last_time.elapsed();
                if elapsed < self.delay {
                    Some(self.delay - elapsed)
                } else {
                    None
                }
            } else {
                None
            }
        }; // Lock released here

        // Sleep outside lock scope to avoid blocking other requests
        if let Some(wait) = wait_time {
            debug!("Rate limiting: waiting {:?}", wait);
            sleep(wait).await;
        }

        // Re-acquire lock only to update timestamp
        let mut last = self.last_request.lock().await;
        *last = Some(tokio::time::Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_rate_limiter() {
        let limiter = RateLimiter::new(2); // 2 requests per second

        let start = tokio::time::Instant::now();
        limiter.wait().await; // First request - no wait
        limiter.wait().await; // Second request - should wait ~500ms
        let elapsed = start.elapsed();

        // Should take at least 500ms for the second request
        assert!(elapsed >= Duration::from_millis(400));
    }

    #[test]
    fn test_fetcher_creation() {
        let fetcher = Fetcher::new("TestBot/1.0".to_string(), 5_242_880);
        assert!(fetcher.is_ok());
    }

    #[test]
    fn http_date_renders_imf_fixdate() {
        let dt = chrono::DateTime::parse_from_rfc3339("2026-04-15T10:22:42Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        assert_eq!(http_date(&dt), "Wed, 15 Apr 2026 10:22:42 GMT");

        // The formats previously sent on If-Modified-Since. RFC 3339 is not an
        // HTTP-date at all; RFC 2822 renders the zone as "+0000", not "GMT".
        assert_ne!(http_date(&dt), dt.to_rfc3339());
        assert_ne!(http_date(&dt), dt.to_rfc2822());
    }
}
