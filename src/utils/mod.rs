// Utility functions
pub mod feed_validation;
pub mod limits;
pub mod log_lines;
pub mod safe_feed;
pub mod safe_http;
pub mod sanitize;
pub mod validation;

/// Run `future`, turning a panic inside it into `Err` with the panic's message,
/// so that one bad document cannot end a background loop.
pub async fn catch_panic<F: std::future::Future>(
    future: F,
) -> std::result::Result<F::Output, String> {
    use futures::FutureExt;

    std::panic::AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .map_err(|panic| {
            panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "panicked".to_string())
        })
}

/// Run CPU-bound work on content from outside on a blocking thread, where it
/// does not hold up the async workers. A panic becomes an error.
pub async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> crate::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| crate::Error::Internal(format!("Processing failed: {e}")))
}

/// Whether image links to `host` stop working after some days: Instagram and
/// Facebook sign them with an expiry date. A stored one is soon a broken image.
fn serves_expiring_links(host: &str) -> bool {
    ["cdninstagram.com", "fbcdn.net"].iter().any(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// Resolve an image URL against a base URL.
/// If the image URL is already absolute, return it as-is.
/// If relative, resolve it against the base URL's path.
/// `None` for anything [`limits::web_url`] refuses, and for links that expire.
pub fn resolve_image_url(image_url: &str, base_url: &str) -> Option<String> {
    // Try parsing as absolute URL first
    if let Ok(url) = url::Url::parse(image_url) {
        if url.host_str().is_some_and(serves_expiring_links) {
            return None;
        }
        return limits::web_url(image_url).map(str::to_string);
    }

    // Resolve relative URL against the base URL
    if let Ok(base) = url::Url::parse(base_url) {
        if let Ok(resolved) = base.join(image_url) {
            return limits::web_url(resolved.as_str()).map(str::to_string);
        }
    }

    None
}

/// The image a recipe declares in its metadata, see [`resolve_image_url`].
pub fn metadata_image_url(
    parsed: &crate::indexer::ParsedRecipeData,
    base_url: &str,
) -> Option<String> {
    let image = parsed.metadata.as_ref()?.image.as_deref()?;
    resolve_image_url(image, base_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_becomes_an_error() {
        assert_eq!(catch_panic(async { 1 }).await, Ok(1));
        let panic: std::result::Result<(), String> =
            catch_panic(async { panic!("bad {}", "recipe") }).await;
        assert_eq!(panic, Err("bad recipe".to_string()));

        assert_eq!(run_blocking(|| 1).await.unwrap(), 1);
        assert!(run_blocking(|| panic!("bad recipe")).await.is_err());
    }
}
