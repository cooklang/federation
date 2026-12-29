// Phase 2: Feed crawling module
// This module handles fetching and parsing RSS/Atom feeds

pub mod fetcher;
pub mod parser;
pub mod scheduler;

use crate::config::CrawlerConfig;
use crate::db::{self, models::*, recipes::FeedUsage, DbPool};
use crate::error::{Error, Result};
use crate::indexer::extras::reindex_recipes;
use crate::indexer::recipe_facts::{allowed_difficulty, RecipeFacts};
use crate::indexer::search::SearchIndex;
use crate::indexer::{parse_cooklang_full, ParsedRecipeData};
use crate::utils::{limits, run_blocking, validation};
use fetcher::{http_date, FetchOutcome, Fetcher, RateLimiter};
use parser::{parse_feed, ParsedEntry};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

/// Time one crawl may spend on a feed's entries. The next crawl continues with
/// the rest. Long enough for a new feed with thousands of recipes at the
/// default rate of one request per second.
const MAX_CRAWL_TIME: Duration = Duration::from_secs(3600);

/// Hosts with a rate limiter before the idle ones are forgotten.
const MAX_RATE_LIMITERS: usize = 1_000;

/// Most recipes kept for one feed, and most bytes of content. The largest feed
/// has under 2,000 recipes in 2 MB.
const MAX_FEED_USAGE: FeedUsage = FeedUsage {
    recipes: 10_000,
    content_bytes: 50 * 1024 * 1024,
};

fn feed_is_full() -> Error {
    Error::Validation(format!(
        "the feed is at its limit of {} recipes or {} bytes",
        MAX_FEED_USAGE.recipes, MAX_FEED_USAGE.content_bytes
    ))
}

/// Result of processing a single feed entry
#[derive(Debug)]
enum ProcessResult {
    /// New recipe was created
    New(i64),
    /// Existing recipe was updated
    Updated(i64),
    /// Recipe was stored without its content, which could not be downloaded
    Incomplete(i64),
    /// Recipe was skipped (no changes detected)
    Skipped,
}

/// Main crawler that orchestrates feed fetching and parsing
pub struct Crawler {
    fetcher: Fetcher,
    rate_limiters: Arc<Mutex<HashMap<String, Arc<RateLimiter>>>>,
    config: CrawlerConfig,
    /// When set, recipes a crawl creates or updates are (re)indexed at the end
    /// of that feed's crawl. CLI crawls leave it unset.
    search_index: Option<Arc<SearchIndex>>,
}

impl Crawler {
    pub fn new(config: CrawlerConfig) -> Result<Self> {
        let fetcher = Fetcher::new(config.user_agent.clone(), config.max_feed_size)?;

        Ok(Self {
            fetcher,
            rate_limiters: Arc::new(Mutex::new(HashMap::new())),
            config,
            search_index: None,
        })
    }

    /// Keep this search index in step with every crawl.
    pub fn with_search_index(mut self, search_index: Arc<SearchIndex>) -> Self {
        self.search_index = Some(search_index);
        self
    }

    /// (Re)index recipes this crawl created or updated, with their tags. A
    /// failure is logged, not returned: the database is already up to date,
    /// and the next change or a `backfill-locales` run re-indexes the recipe.
    async fn index_changed_recipes(&self, pool: &DbPool, recipe_ids: &[i64]) {
        let Some(search_index) = &self.search_index else {
            return;
        };

        match reindex_recipes(pool, search_index, recipe_ids).await {
            Ok(count) => debug!("Indexed {} changed recipes", count),
            Err(e) => warn!(
                "Failed to update the search index for {} recipes: {}",
                recipe_ids.len(),
                e
            ),
        }
    }

    /// Crawl a single feed by URL
    pub async fn crawl_feed(&self, pool: &DbPool, feed_url: &str) -> Result<CrawlResult> {
        info!("Crawling feed: {}", feed_url);

        // Validate URL
        let url = validation::validate_url(feed_url)?;
        let domain = url
            .host_str()
            .ok_or_else(|| Error::Validation("Invalid URL: no host".to_string()))?;

        // Get or create feed in database
        let feed = match db::feeds::get_feed_by_url(pool, feed_url).await? {
            Some(feed) => feed,
            None => {
                let new_feed = NewFeed {
                    url: feed_url.to_string(),
                    title: None,
                };
                db::feeds::create_feed(pool, &new_feed).await?
            }
        };

        // Apply rate limiting per domain
        self.apply_rate_limit(domain).await;

        // Fetch feed with conditional requests
        let fetch_result = match self
            .fetcher
            .fetch_with_conditions(
                feed_url,
                feed.etag.as_deref(),
                feed.last_modified.as_ref().map(http_date).as_deref(),
            )
            .await
        {
            Ok(FetchOutcome::Fetched(result)) => result,
            Ok(FetchOutcome::NotModified) => {
                // The feed is healthy, it just has nothing new for us.
                info!("Feed {} unchanged since last crawl (304)", feed_url);
                db::feeds::mark_feed_unchanged(pool, feed.id).await?;

                return Ok(CrawlResult {
                    feed_id: feed.id,
                    new_recipes: 0,
                    updated_recipes: 0,
                    skipped_recipes: 0,
                });
            }
            Err(e) => {
                error!("Failed to fetch feed {}: {}", feed_url, e);
                db::feeds::increment_error_count(pool, feed.id).await?;
                db::feeds::update_feed_status(
                    pool,
                    feed.id,
                    "error",
                    feed.error_count + 1,
                    Some(e.to_string()),
                )
                .await?;
                return Err(e);
            }
        };

        // Parse feed
        let content = fetch_result.content;
        let parsed_feed = match run_blocking(move || parse_feed(&content))
            .await
            .and_then(|parsed| parsed)
        {
            Ok(parsed) => parsed,
            Err(e) => {
                error!("Failed to parse feed {}: {}", feed_url, e);
                db::feeds::increment_error_count(pool, feed.id).await?;
                db::feeds::update_feed_status(
                    pool,
                    feed.id,
                    "error",
                    feed.error_count + 1,
                    Some(e.to_string()),
                )
                .await?;
                return Err(e);
            }
        };

        // Update feed title and author if not set
        // Note: Using parameterized queries with bind() which are safe from SQL injection
        if feed.title.is_none() {
            if let Some(title) = &parsed_feed.title {
                sqlx::query("UPDATE feeds SET title = ? WHERE id = ?")
                    .bind(limits::shorten(title, limits::MAX_TITLE_CHARS))
                    .bind(feed.id)
                    .execute(pool)
                    .await?;
            }
        }
        if feed.author.is_none() {
            if let Some(author) = &parsed_feed.author {
                sqlx::query("UPDATE feeds SET author = ? WHERE id = ?")
                    .bind(limits::shorten(author, limits::MAX_TITLE_CHARS))
                    .bind(feed.id)
                    .execute(pool)
                    .await?;
            }
        }

        // Process entries
        let mut new_recipes = 0;
        let mut updated_recipes = 0;
        let mut skipped_recipes = 0;
        let mut failed_recipes = 0;

        let mut changed_recipe_ids = Vec::new();

        let started = Instant::now();
        let mut finished = true;

        for entry in parsed_feed.entries {
            // An entry can take minutes when its host is slow, and the other
            // feeds are waiting.
            if started.elapsed() > MAX_CRAWL_TIME {
                warn!("Stopping the crawl of {}: it takes too long", feed_url);
                finished = false;
                break;
            }
            match self.process_entry(pool, feed.id, &entry).await {
                Ok(ProcessResult::New(recipe_id)) => {
                    new_recipes += 1;
                    changed_recipe_ids.push(recipe_id);
                }
                Ok(ProcessResult::Updated(recipe_id)) => {
                    updated_recipes += 1;
                    changed_recipe_ids.push(recipe_id);
                }
                Ok(ProcessResult::Incomplete(recipe_id)) => {
                    failed_recipes += 1;
                    changed_recipe_ids.push(recipe_id);
                }
                Ok(ProcessResult::Skipped) => skipped_recipes += 1,
                Err(e) => {
                    // An entry we refuse is refused again next time.
                    failed_recipes += usize::from(!matches!(e, Error::Validation(_)));
                    let id = limits::shorten(&entry.id, 200);
                    warn!("Failed to process entry {}: {}", id, e);
                }
            }
        }

        self.index_changed_recipes(pool, &changed_recipe_ids).await;

        // Remember this version of the feed only when all its entries are
        // processed. Otherwise the crawl would not be resumed, nor the failed
        // entries retried: the server would answer the next request with "not
        // modified".
        let last_modified = fetch_result
            .last_modified
            .and_then(|s| chrono::DateTime::parse_from_rfc2822(&s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        let (etag, last_modified) = if finished && failed_recipes == 0 {
            (fetch_result.etag.as_deref(), last_modified)
        } else {
            (None, None)
        };
        db::feeds::update_feed_fetch_info(pool, feed.id, etag, last_modified).await?;

        // Mark feed as active (reset error count)
        db::feeds::update_feed_status(pool, feed.id, "active", 0, None).await?;

        info!(
            "Completed crawl of {}: {} new, {} updated, {} skipped (cached), {} failed",
            feed_url, new_recipes, updated_recipes, skipped_recipes, failed_recipes
        );

        Ok(CrawlResult {
            feed_id: feed.id,
            new_recipes,
            updated_recipes,
            skipped_recipes,
        })
    }

    async fn process_entry(
        &self,
        pool: &DbPool,
        feed_id: i64,
        entry: &ParsedEntry,
    ) -> Result<ProcessResult> {
        // Skip entries without enclosure URL (no .cook file)
        let enclosure_url = entry
            .enclosure_url
            .as_ref()
            .ok_or_else(|| Error::Validation("no enclosure URL".to_string()))?;
        if entry.id.len().max(enclosure_url.len()) > limits::MAX_URL_BYTES {
            return Err(Error::Validation(format!(
                "the id or enclosure URL is longer than {} bytes",
                limits::MAX_URL_BYTES
            )));
        }

        // Check if recipe already exists
        let existing_recipe =
            db::recipes::find_by_feed_and_external_id(pool, feed_id, &entry.id).await?;

        // Determine if we need to fetch content based on entry's updated timestamp
        let should_fetch = match &existing_recipe {
            Some(recipe) => {
                // If entry has updated timestamp, compare with stored feed_entry_updated
                match (entry.updated, recipe.feed_entry_updated) {
                    (Some(entry_updated), Some(stored_updated)) => {
                        // Only fetch if entry has been updated since last fetch
                        if entry_updated > stored_updated {
                            debug!(
                                "Entry {} updated ({} > {}), will fetch",
                                entry.id, entry_updated, stored_updated
                            );
                            true
                        } else {
                            debug!(
                                "Entry {} unchanged ({} <= {}), skipping fetch",
                                entry.id, entry_updated, stored_updated
                            );
                            false
                        }
                    }
                    (Some(_entry_updated), None) => {
                        // First time we're tracking entry updated timestamp
                        debug!(
                            "Entry {} has updated timestamp, stored doesn't - will fetch",
                            entry.id
                        );
                        true
                    }
                    (None, _) => {
                        // Entry doesn't have updated timestamp, use conditional HTTP request
                        debug!(
                            "Entry {} has no updated timestamp, will use conditional fetch",
                            entry.id
                        );
                        true
                    }
                }
            }
            None => {
                // Nothing to fetch if there is no room for it
                if db::recipes::feed_usage(pool, feed_id).await?.recipes >= MAX_FEED_USAGE.recipes {
                    return Err(feed_is_full());
                }
                // New recipe, definitely need to fetch
                debug!("Entry {} is new, will fetch", entry.id);
                true
            }
        };

        if !should_fetch {
            // Entry hasn't changed based on feed timestamp, skip fetch entirely
            return Ok(ProcessResult::Skipped);
        }

        // Extract domain for rate limiting
        let url = validation::validate_url(enclosure_url)?;
        let domain = url
            .host_str()
            .ok_or_else(|| Error::Validation("Invalid enclosure URL: no host".to_string()))?;

        // Apply rate limiting before fetching recipe content
        self.apply_rate_limit(domain).await;

        // Fetch content with conditional request if we have cached ETag/Last-Modified
        let (content, content_etag, content_last_modified) = match &existing_recipe {
            Some(recipe) => {
                // Use conditional request with stored caching headers
                let result = self
                    .fetch_enclosure(
                        enclosure_url,
                        recipe.content_etag.as_deref(),
                        recipe
                            .content_last_modified
                            .as_ref()
                            .map(http_date)
                            .as_deref(),
                    )
                    .await;

                match result {
                    Ok(FetchOutcome::Fetched(fetched)) => {
                        debug!("Fetched updated content for {}", entry.id);
                        (Some(fetched.content), fetched.etag, fetched.last_modified)
                    }
                    Ok(FetchOutcome::NotModified) => {
                        // Content unchanged, just update the feed_entry_updated timestamp
                        debug!("Content not modified for {} (304)", entry.id);
                        db::recipes::update_feed_entry_timestamp(
                            pool,
                            recipe.id,
                            entry.updated.as_ref(),
                        )
                        .await?;
                        return Ok(ProcessResult::Skipped);
                    }
                    Err(e) => {
                        warn!(
                            "Failed to fetch recipe content from {}: {}",
                            enclosure_url, e
                        );
                        (None, None, None)
                    }
                }
            }
            None => {
                // New recipe, fetch without conditional headers
                match self.fetch_enclosure(enclosure_url, None, None).await {
                    Ok(FetchOutcome::Fetched(fetched)) => {
                        (Some(fetched.content), fetched.etag, fetched.last_modified)
                    }
                    Ok(FetchOutcome::NotModified) => {
                        // Shouldn't happen without conditional headers, but handle gracefully
                        warn!(
                            "Server returned 304 for {} despite no conditional headers",
                            enclosure_url
                        );
                        (None, None, None)
                    }
                    Err(e) => {
                        warn!(
                            "Failed to fetch recipe content from {}: {}",
                            enclosure_url, e
                        );
                        (None, None, None)
                    }
                }
            }
        };

        store_entry(
            pool,
            feed_id,
            entry,
            enclosure_url,
            existing_recipe,
            FetchedContent {
                content,
                etag: content_etag,
                last_modified: content_last_modified,
            },
        )
        .await
    }

    /// Fetch a `.cook` enclosure, refusing one larger than the smaller of the
    /// maximum recipe size and the maximum feed size. The two are configured
    /// independently, so either can be the smaller one.
    async fn fetch_enclosure(
        &self,
        enclosure_url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome> {
        let max_size = self.config.max_recipe_size.min(self.config.max_feed_size);
        self.fetcher
            .fetch_with_limit(enclosure_url, etag, last_modified, max_size)
            .await
    }

    async fn apply_rate_limit(&self, domain: &str) {
        let mut limiters = self.rate_limiters.lock().await;

        // Feeds choose the hosts, so the map must not keep them all.
        if limiters.len() >= MAX_RATE_LIMITERS && !limiters.contains_key(domain) {
            limiters.retain(|_, limiter| Arc::strong_count(limiter) > 1 || !limiter.is_idle());
        }

        let limiter = limiters
            .entry(domain.to_string())
            .or_insert_with(|| Arc::new(RateLimiter::new(self.config.rate_limit)));

        let limiter = Arc::clone(limiter);
        drop(limiters);

        limiter.wait().await;
    }

    /// Parse feed content
    pub fn parse_feed(&self, content: &str) -> Result<parser::ParsedFeed> {
        parser::parse_feed(content)
    }
}

/// A `.cook` enclosure as fetched: its content (None when the fetch failed)
/// and the caching headers that came with it.
struct FetchedContent {
    content: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
}

/// Create or update the recipe for a feed entry from its fetched enclosure.
/// Database only: no network calls.
async fn store_entry(
    pool: &DbPool,
    feed_id: i64,
    entry: &ParsedEntry,
    enclosure_url: &str,
    existing_recipe: Option<Recipe>,
    fetched: FetchedContent,
) -> Result<ProcessResult> {
    let FetchedContent {
        content,
        etag: content_etag,
        last_modified: content_last_modified,
    } = fetched;

    // Parse Last-Modified string to DateTime
    let content_last_modified_dt = content_last_modified
        .as_ref()
        .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    // Calculate the content hash for deduplication, and parse the Cooklang
    // content once: it feeds both the image fallback and locale resolution, on
    // the create and the update path alike.
    let title = entry.title.clone();
    let (content, content_hash, parsed_content) = run_blocking(move || {
        let hash = content
            .as_ref()
            .map(|c| db::recipes::calculate_content_hash(&title, Some(c)));
        let parsed = content.as_ref().and_then(|c| parse_cooklang_full(c).ok());
        (content, hash, parsed)
    })
    .await?;

    // Nothing removes a feed's recipes, so what it may add is limited in total.
    // An update that does not grow a recipe is always possible.
    let usage = db::recipes::feed_usage(pool, feed_id).await?;
    let stored = |recipe: &Recipe| recipe.content.as_ref().map_or(0, String::len);
    let growth = content.as_ref().map_or(0, String::len) as i64
        - existing_recipe.as_ref().map_or(0, stored) as i64;
    if (existing_recipe.is_none() && usage.recipes >= MAX_FEED_USAGE.recipes)
        || (growth > 0 && usage.content_bytes + growth > MAX_FEED_USAGE.content_bytes)
    {
        return Err(feed_is_full());
    }

    let locale = parsed_content
        .as_ref()
        .and_then(crate::indexer::resolve_locale);
    let (locale_code, locale_source) = match &locale {
        Some(l) => (Some(l.code.as_str()), Some(l.source.as_str())),
        None => (None, None),
    };
    let facts = entry_facts(entry, parsed_content.as_ref(), existing_recipe.as_ref());

    // Image URL: prefer the feed entry's image, fall back to Cooklang metadata
    let image_url = entry
        .image_url
        .as_deref()
        .and_then(|image| resolve_image_url(image, enclosure_url))
        .or_else(|| metadata_image_url(parsed_content.as_ref()?, enclosure_url));

    let downloaded = content.is_some();
    let result = match existing_recipe {
        Some(recipe) => {
            // Update existing recipe with new content
            if let Some(ref content_str) = content {
                db::recipes::update_recipe_with_content(
                    pool,
                    recipe.id,
                    content_str,
                    content_hash.as_deref(),
                    None,
                    None,
                    None,
                    locale_code,
                    locale_source,
                )
                .await?;
                db::recipes::update_recipe_facts(
                    pool,
                    recipe.id,
                    facts.servings,
                    facts.total_time_minutes,
                    facts.difficulty.as_deref(),
                )
                .await?;
                // Content that did not parse does not tell that the recipe
                // has no image anymore.
                if image_url.is_some() || parsed_content.is_some() {
                    db::recipes::set_image_url(pool, recipe.id, image_url.as_deref()).await?;
                }
            }

            // Update tags
            if !entry.tags.is_empty() {
                db::tags::set_recipe_tags(pool, recipe.id, &entry.tags).await?;
            }

            debug!("Updated recipe {}: {}", recipe.id, recipe.title);
            ProcessResult::Updated(recipe.id)
        }
        None => {
            // Create new recipe
            let new_recipe = NewRecipe {
                feed_id,
                external_id: entry.id.clone(),
                title: entry.title.clone(),
                source_url: entry.source_url.clone(),
                enclosure_url: enclosure_url.to_string(),
                content,
                summary: entry.summary.clone(),
                servings: facts.servings,
                total_time_minutes: facts.total_time_minutes,
                active_time_minutes: entry.metadata.active_time,
                difficulty: facts.difficulty.clone(),
                image_url,
                // Lists are sorted by this date, so one in the future would
                // keep the recipe on top.
                published_at: entry.published.map(|date| date.min(chrono::Utc::now())),
                content_hash,
                content_etag: None,
                content_last_modified: None,
                feed_entry_updated: None,
                locale: locale_code.map(str::to_string),
                locale_source: locale_source.map(str::to_string),
            };

            let (recipe, _) = db::recipes::get_or_create_recipe(pool, &new_recipe).await?;

            // Add tags
            if !entry.tags.is_empty() {
                db::tags::set_recipe_tags(pool, recipe.id, &entry.tags).await?;
            }

            debug!("Created new recipe {}: {}", recipe.id, recipe.title);
            ProcessResult::New(recipe.id)
        }
    };

    // Ingredients come from the `.cook` content, as for GitHub recipes. When
    // the content did not parse (or could not be fetched), the stored
    // ingredients stay, like the stored facts do.
    if let (Some(parsed), ProcessResult::New(recipe_id) | ProcessResult::Updated(recipe_id)) =
        (&parsed_content, &result)
    {
        db::ingredients::store_parsed_ingredients(pool, *recipe_id, parsed).await?;
    }

    // Only now that everything is stored, so the next crawl retries an entry
    // that failed above or whose content could not be downloaded.
    match result {
        ProcessResult::New(recipe_id) | ProcessResult::Updated(recipe_id) if !downloaded => {
            Ok(ProcessResult::Incomplete(recipe_id))
        }
        ProcessResult::New(recipe_id) | ProcessResult::Updated(recipe_id) => {
            db::recipes::set_fetched_version(
                pool,
                recipe_id,
                content_etag.as_deref(),
                content_last_modified_dt.as_ref(),
                entry.updated.as_ref(),
            )
            .await?;
            Ok(result)
        }
        result => Ok(result),
    }
}

#[derive(Debug)]
pub struct CrawlResult {
    pub feed_id: i64,
    pub new_recipes: usize,
    pub updated_recipes: usize,
    pub skipped_recipes: usize,
}

use crate::utils::{metadata_image_url, resolve_image_url};

/// Servings, total time and difficulty for a feed entry. Values the feed
/// entry states win, and the `.cook` enclosure's Cooklang metadata fills the
/// rest. When the content did not parse, the `stored` row (if the recipe
/// exists) fills the rest instead, so a broken update never wipes known
/// values. A feed difficulty other than easy/medium/hard counts as not stated.
/// (`parse_entry` does not read any from the feed XML yet.)
fn entry_facts(
    entry: &ParsedEntry,
    parsed: Option<&ParsedRecipeData>,
    stored: Option<&Recipe>,
) -> RecipeFacts {
    let from_entry = RecipeFacts {
        servings: entry.metadata.servings,
        total_time_minutes: entry.metadata.total_time,
        difficulty: entry
            .metadata
            .difficulty
            .as_deref()
            .and_then(allowed_difficulty),
    };
    match (parsed, stored) {
        (Some(parsed), _) => from_entry.or(parsed.facts.clone()),
        (None, Some(stored)) => from_entry.or(RecipeFacts::from_recipe(stored)),
        (None, None) => from_entry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CrawlerConfig;

    #[test]
    fn test_crawler_creation() {
        let config = CrawlerConfig {
            interval_seconds: 3600,
            max_feed_size: 5_242_880,
            max_recipe_size: 1_048_576,
            rate_limit: 1,
            user_agent: "TestBot/1.0".to_string(),
        };

        let crawler = Crawler::new(config);
        assert!(crawler.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_hosts_are_forgotten() {
        let crawler = Crawler::new(CrawlerConfig {
            interval_seconds: 3600,
            max_feed_size: 5_242_880,
            max_recipe_size: 1_048_576,
            rate_limit: 1,
            user_agent: "TestBot/1.0".to_string(),
        })
        .unwrap();
        for host in 0..MAX_RATE_LIMITERS {
            crawler.apply_rate_limit(&format!("{host}.example")).await;
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        crawler.apply_rate_limit("busy.example").await;
        assert_eq!(crawler.rate_limiters.lock().await.len(), 1);

        // Still limited: a host that was just used is not forgotten.
        let start = tokio::time::Instant::now();
        crawler.apply_rate_limit("busy.example").await;
        assert!(start.elapsed() >= Duration::from_millis(900));
    }

    #[test]
    fn test_resolve_image_url_absolute() {
        let result = resolve_image_url(
            "https://example.com/images/photo.jpg",
            "https://example.com/recipes/cake.cook",
        );
        assert_eq!(
            result,
            Some("https://example.com/images/photo.jpg".to_string())
        );
    }

    #[test]
    fn test_resolve_image_url_refuses_links_that_expire() {
        for url in [
            "https://scontent-iad3-1.cdninstagram.com/v/a.jpg?oe=69",
            "https://scontent.xx.fbcdn.net/v/a.jpg?oe=69",
        ] {
            assert_eq!(resolve_image_url(url, "https://example.com/a.cook"), None);
        }
        assert!(resolve_image_url("https://notfbcdn.net/a.jpg", "https://example.com/").is_some());
    }

    #[test]
    fn test_resolve_image_url_relative_filename() {
        let result = resolve_image_url(
            "Lemon Drop.jpeg",
            "https://example.com/recipes/Lemon Drop.cook",
        );
        assert_eq!(
            result,
            Some("https://example.com/recipes/Lemon%20Drop.jpeg".to_string())
        );
    }

    #[test]
    fn test_resolve_image_url_relative_path() {
        let result = resolve_image_url(
            "../images/photo.jpg",
            "https://example.com/recipes/cake.cook",
        );
        assert_eq!(
            result,
            Some("https://example.com/images/photo.jpg".to_string())
        );
    }

    #[test]
    fn test_resolve_image_url_absolute_path() {
        let result =
            resolve_image_url("/images/photo.jpg", "https://example.com/recipes/cake.cook");
        assert_eq!(
            result,
            Some("https://example.com/images/photo.jpg".to_string())
        );
    }

    fn test_config() -> CrawlerConfig {
        CrawlerConfig {
            interval_seconds: 3600,
            max_feed_size: 5_242_880,
            max_recipe_size: 1_048_576,
            rate_limit: 1,
            user_agent: "TestBot/1.0".to_string(),
        }
    }

    /// Serve a `.cook` file of `size` bytes from a loopback server and fetch it
    /// as an enclosure, with these two limits configured.
    async fn fetch_enclosure_of(
        size: usize,
        max_feed_size: usize,
        max_recipe_size: usize,
        chunked: bool,
    ) -> Result<FetchOutcome> {
        let mut server = mockito::Server::new_async().await;
        let mock = server.mock("GET", "/stew.cook");
        let body = "a".repeat(size);
        let mock = if chunked {
            // No Content-Length, so only the check on the body can refuse it.
            mock.with_chunked_body(move |w| w.write_all(body.as_bytes()))
        } else {
            mock.with_body(body)
        };
        let mock = mock.expect(1).create_async().await;

        let crawler = Crawler::new(CrawlerConfig {
            max_feed_size,
            max_recipe_size,
            ..test_config()
        })
        .unwrap();
        let url = format!("http://{}/stew.cook", server.socket_address());
        let result = crawler.fetch_enclosure(&url, None, None).await;

        // A refusal must come from the size of the answer, not from a request
        // that never reached the server.
        mock.assert_async().await;
        result
    }

    fn assert_refused_for_size(result: Result<FetchOutcome>) {
        assert!(
            matches!(&result, Err(Error::Validation(m)) if m.contains("exceeds maximum 1000")),
            "expected a size refusal, got {result:?}"
        );
    }

    #[tokio::test]
    async fn an_enclosure_over_the_recipe_limit_is_refused() {
        // Within the feed limit, so only the recipe limit refuses it.
        assert_refused_for_size(fetch_enclosure_of(1500, 2000, 1000, false).await);
        assert_refused_for_size(fetch_enclosure_of(1500, 2000, 1000, true).await);
    }

    #[tokio::test]
    async fn an_enclosure_over_a_smaller_feed_limit_is_refused() {
        // Within the recipe limit, so only the feed limit refuses it.
        assert_refused_for_size(fetch_enclosure_of(1500, 1000, 2000, false).await);
        assert_refused_for_size(fetch_enclosure_of(1500, 1000, 2000, true).await);
    }

    #[tokio::test]
    async fn an_enclosure_within_both_limits_is_fetched() {
        for (max_feed_size, max_recipe_size) in [(2000, 1000), (1000, 2000)] {
            match fetch_enclosure_of(1000, max_feed_size, max_recipe_size, false).await {
                Ok(FetchOutcome::Fetched(fetched)) => assert_eq!(fetched.content.len(), 1000),
                other => panic!("expected the enclosure, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_feed_over_the_recipe_limit_is_still_fetched() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/feed.xml")
            .with_body("a".repeat(1500))
            .create_async()
            .await;
        let crawler = Crawler::new(CrawlerConfig {
            max_feed_size: 2000,
            max_recipe_size: 1000,
            ..test_config()
        })
        .unwrap();

        let url = format!("http://{}/feed.xml", server.socket_address());
        let fetched = crawler.fetcher.fetch(&url).await.unwrap();
        assert_eq!(fetched.content.len(), 1500);
    }

    async fn seeded_pool() -> (DbPool, i64) {
        use crate::db::models::{NewFeed, NewRecipe};

        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let feed = db::feeds::create_feed(
            &pool,
            &NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Jane's Kitchen".to_string()),
            },
        )
        .await
        .unwrap();
        let recipe = db::recipes::create_recipe(
            &pool,
            &NewRecipe {
                feed_id: feed.id,
                external_id: "cookies".to_string(),
                title: "Chocolate Chip Cookies".to_string(),
                source_url: None,
                enclosure_url: "https://example.com/cookies.cook".to_string(),
                content: Some("Mix @flour{250%g}.".to_string()),
                summary: None,
                servings: Some(24),
                total_time_minutes: Some(45),
                active_time_minutes: None,
                difficulty: Some("easy".to_string()),
                image_url: None,
                published_at: None,
                content_hash: None,
                content_etag: None,
                content_last_modified: None,
                feed_entry_updated: None,
                locale: None,
                locale_source: None,
            },
        )
        .await
        .unwrap();
        db::tags::set_recipe_tags(&pool, recipe.id, &["dessert".to_string()])
            .await
            .unwrap();
        (pool, recipe.id)
    }

    #[tokio::test]
    async fn changed_recipes_are_indexed_with_their_tags() {
        use crate::indexer::filters::{SearchFilters, SortOrder};
        use crate::indexer::{SearchIndex, SearchQuery};

        let (pool, recipe_id) = seeded_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(SearchIndex::new(dir.path()).unwrap());
        let crawler = Crawler::new(test_config())
            .unwrap()
            .with_search_index(index.clone());

        crawler.index_changed_recipes(&pool, &[recipe_id]).await;

        let results = index
            .search_with(
                &SearchQuery {
                    q: String::new(),
                    page: 1,
                    limit: 10,
                    locale: None,
                },
                &SearchFilters {
                    tags: vec!["dessert".to_string()],
                    max_time: Some(60),
                    ..SearchFilters::default()
                },
                SortOrder::Relevance,
                100,
            )
            .unwrap();
        assert_eq!(results.results.len(), 1);
        assert_eq!(results.results[0].recipe_id, recipe_id);
        assert_eq!(
            results.results[0].feed_title.as_deref(),
            Some("Jane's Kitchen")
        );
    }

    #[tokio::test]
    async fn without_a_search_index_changed_recipes_are_left_alone() {
        let (pool, recipe_id) = seeded_pool().await;
        let crawler = Crawler::new(test_config()).unwrap();
        // Must neither panic nor error: CLI crawls run without an index.
        crawler.index_changed_recipes(&pool, &[recipe_id]).await;
    }

    #[tokio::test]
    async fn an_indexing_failure_is_logged_not_fatal() {
        use crate::indexer::SearchIndex;

        let (pool, _) = seeded_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(SearchIndex::new(dir.path()).unwrap());
        let crawler = Crawler::new(test_config())
            .unwrap()
            .with_search_index(index.clone());

        // A recipe id with no row makes `reindex_recipes` fail; the crawl
        // must carry on, and the writer gate must be free afterwards.
        crawler.index_changed_recipes(&pool, &[i64::MAX]).await;
        assert!(index.locked_writer().await.is_ok());
    }

    fn entry_with(metadata: crate::crawler::parser::RecipeMetadata) -> ParsedEntry {
        ParsedEntry {
            id: "stew".to_string(),
            title: "Stew".to_string(),
            summary: None,
            source_url: None,
            enclosure_url: Some("https://example.com/stew.cook".to_string()),
            image_url: None,
            published: None,
            updated: None,
            tags: Vec::new(),
            metadata,
        }
    }

    fn stew() -> crate::indexer::ParsedRecipeData {
        parse_cooklang_full(
            "---\nservings: 4\ntime: 1h 30min\ndifficulty: Medium\n---\nSimmer @beef{500%g}.\n",
        )
        .unwrap()
    }

    #[test]
    fn cooklang_metadata_fills_what_the_feed_entry_leaves_out() {
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        assert_eq!(
            entry_facts(&entry, Some(&stew()), None),
            RecipeFacts {
                servings: Some(4),
                total_time_minutes: Some(90),
                difficulty: Some("medium".to_string()),
            }
        );
    }

    #[test]
    fn feed_entry_values_win_over_cooklang_metadata() {
        let entry = entry_with(crate::crawler::parser::RecipeMetadata {
            servings: Some(2),
            total_time: None,
            active_time: None,
            difficulty: Some("hard".to_string()),
        });
        assert_eq!(
            entry_facts(&entry, Some(&stew()), None),
            RecipeFacts {
                servings: Some(2),
                total_time_minutes: Some(90),
                difficulty: Some("hard".to_string()),
            }
        );
    }

    #[test]
    fn without_parsed_content_only_feed_entry_values_are_used() {
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        assert_eq!(entry_facts(&entry, None, None), RecipeFacts::default());
    }

    #[test]
    fn feed_difficulty_outside_the_allowed_values_falls_back_to_metadata() {
        let easy = parse_cooklang_full("---\ndifficulty: Easy\n---\nStir.\n").unwrap();
        let moderate = entry_with(crate::crawler::parser::RecipeMetadata {
            difficulty: Some("Moderate".to_string()),
            ..Default::default()
        });
        assert_eq!(
            entry_facts(&moderate, Some(&easy), None)
                .difficulty
                .as_deref(),
            Some("easy")
        );

        let shouting = entry_with(crate::crawler::parser::RecipeMetadata {
            difficulty: Some("HARD".to_string()),
            ..Default::default()
        });
        assert_eq!(
            entry_facts(&shouting, Some(&easy), None)
                .difficulty
                .as_deref(),
            Some("hard")
        );
        assert_eq!(entry_facts(&moderate, None, None).difficulty, None);
    }

    #[tokio::test]
    async fn updated_content_that_does_not_parse_keeps_the_stored_facts() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        assert!(parse_cooklang_full("Stir @salt{%}.\n").is_err());

        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        assert_eq!(
            entry_facts(&entry, None, Some(&stored)),
            RecipeFacts {
                servings: Some(24),
                total_time_minutes: Some(45),
                difficulty: Some("easy".to_string()),
            }
        );

        // Values the feed entry states still win over the stored ones.
        let entry = entry_with(crate::crawler::parser::RecipeMetadata {
            servings: Some(2),
            ..Default::default()
        });
        assert_eq!(entry_facts(&entry, None, Some(&stored)).servings, Some(2));
    }

    #[tokio::test]
    async fn updated_content_that_parses_replaces_the_stored_facts() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        let bare = parse_cooklang_full("Stir.\n").unwrap();
        // A file that parses without the keys clears them, stored row or not.
        assert_eq!(
            entry_facts(&entry, Some(&bare), Some(&stored)),
            RecipeFacts::default()
        );
    }

    fn fetched(content: &str) -> FetchedContent {
        FetchedContent {
            content: Some(content.to_string()),
            etag: None,
            last_modified: None,
        }
    }

    async fn ingredient_names(pool: &DbPool, recipe_id: i64) -> Vec<String> {
        let mut names: Vec<String> = db::ingredients::get_ingredients_for_recipe(pool, recipe_id)
            .await
            .unwrap()
            .into_iter()
            .map(|ingredient| ingredient.name)
            .collect();
        names.sort();
        names
    }

    fn recipe_id_of(result: ProcessResult) -> i64 {
        match result {
            ProcessResult::New(id) | ProcessResult::Updated(id) => id,
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_new_feed_recipe_stores_its_ingredients() {
        let (pool, _) = seeded_pool().await;
        let feed = db::feeds::get_feed_by_url(&pool, "https://example.com/feed.xml")
            .await
            .unwrap()
            .unwrap();
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());

        let result = store_entry(
            &pool,
            feed.id,
            &entry,
            "https://example.com/stew.cook",
            None,
            fetched("Simmer @beef{500%g} with @Peanut{2%tbsp}.\n"),
        )
        .await
        .unwrap();

        assert_eq!(
            ingredient_names(&pool, recipe_id_of(result)).await,
            vec!["beef", "peanut"]
        );
    }

    #[tokio::test]
    async fn an_updated_feed_recipe_gets_the_image_of_its_new_content() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        assert_eq!(stored.image_url, None);
        let mut entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        entry.id = stored.external_id.clone();
        let update = |content: &'static str| {
            let (pool, stored, entry) = (pool.clone(), stored.clone(), entry.clone());
            async move {
                store_entry(
                    &pool,
                    stored.feed_id,
                    &entry,
                    "https://example.com/stew.cook",
                    Some(stored.clone()),
                    fetched(content),
                )
                .await
                .unwrap();
                db::recipes::get_recipe(&pool, stored.id)
                    .await
                    .unwrap()
                    .image_url
            }
        };

        let image = Some("https://example.com/stew.jpg".to_string());
        assert_eq!(update("---\nimage: stew.jpg\n---\nSimmer.\n").await, image);
        // Content that does not parse tells nothing about the image.
        assert_eq!(update("Stir @salt{%}.\n").await, image);
        assert_eq!(update("Simmer.\n").await, None);
    }

    #[tokio::test]
    async fn a_new_feed_recipe_is_stored_within_the_card_limits() {
        let (pool, _) = seeded_pool().await;
        let feed = db::feeds::get_feed_by_url(&pool, "https://example.com/feed.xml")
            .await
            .unwrap()
            .unwrap();
        let mut entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        entry.title = "ä".repeat(1_000);
        entry.summary = Some("ü".repeat(100_000));
        entry.source_url = Some(format!("https://example.com/{}", "a".repeat(10_000)));
        entry.image_url = Some(format!("data:image/png;base64,{}", "A".repeat(10_000)));
        entry.published = Some(chrono::Utc::now() + chrono::Duration::days(3_650));

        let result = store_entry(
            &pool,
            feed.id,
            &entry,
            "https://example.com/stew.cook",
            None,
            fetched("---\nimage: stew.jpg\n---\nSimmer.\n"),
        )
        .await
        .unwrap();

        let recipe = db::recipes::get_recipe(&pool, recipe_id_of(result))
            .await
            .unwrap();
        assert_eq!(recipe.title.chars().count(), limits::MAX_TITLE_CHARS);
        assert_eq!(
            recipe.summary.unwrap().chars().count(),
            limits::MAX_SUMMARY_CHARS
        );
        assert_eq!(recipe.source_url, None);
        // The recipe's own image stands in for the refused one.
        assert_eq!(
            recipe.image_url.as_deref(),
            Some("https://example.com/stew.jpg")
        );
        assert!(recipe.published_at.unwrap() <= chrono::Utc::now());

        // Lists leave the content out, and look-ups by id keep the given order.
        let listed = db::recipes::list_all_recipes(&pool, 10, 0).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|r| r.content.is_none()));
        let mut ids: Vec<i64> = listed.iter().map(|r| r.id).collect();
        ids.sort();
        ids.reverse();
        let by_id = db::recipes::list_recipes_by_ids(&pool, &[ids[0], 999, ids[1]])
            .await
            .unwrap();
        assert_eq!(by_id.iter().map(|r| r.id).collect::<Vec<_>>(), ids);
    }

    #[tokio::test]
    async fn a_feed_can_only_fill_its_share_of_the_database() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        let feed_id = stored.feed_id;
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        let store = |existing: Option<Recipe>, content: String| {
            let (pool, entry) = (pool.clone(), entry.clone());
            async move {
                let url = "https://example.com/new.cook";
                store_entry(&pool, feed_id, &entry, url, existing, fetched(&content)).await
            }
        };

        // Full by size: nothing may grow, but a recipe may still get shorter.
        let limit = MAX_FEED_USAGE.content_bytes as usize;
        db::recipes::update_recipe_content(&pool, recipe_id, &"a".repeat(limit))
            .await
            .unwrap();
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        assert!(store(None, "Stir.\n".to_string()).await.is_err());
        assert!(store(Some(stored), "Stir.\n".to_string()).await.is_ok());

        // Full by count: no new recipe, but updates go on.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
             INSERT INTO recipes (feed_id, external_id, title, enclosure_url)
             SELECT ?, 'n' || i, 't', 'u' FROM n",
        )
        .bind(MAX_FEED_USAGE.recipes - 1)
        .bind(feed_id)
        .execute(&pool)
        .await
        .unwrap();
        let usage = db::recipes::feed_usage(&pool, feed_id).await.unwrap();
        assert_eq!(usage.recipes, MAX_FEED_USAGE.recipes);
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        assert!(store(None, "Stir.\n".to_string()).await.is_err());
        assert!(store(Some(stored), "Stir well.\n".to_string())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn updated_feed_content_replaces_the_stored_ingredients() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());

        store_entry(
            &pool,
            stored.feed_id,
            &entry,
            "https://example.com/cookies.cook",
            Some(stored),
            fetched("Mix @flour{250%g} and @peanut butter{100%g}.\n"),
        )
        .await
        .unwrap();

        assert_eq!(
            ingredient_names(&pool, recipe_id).await,
            vec!["flour", "peanut butter"]
        );
    }

    #[tokio::test]
    async fn updated_feed_content_that_does_not_parse_keeps_the_stored_ingredients() {
        let (pool, recipe_id) = seeded_pool().await;
        db::ingredients::set_recipe_ingredients(
            &pool,
            recipe_id,
            &[RecipeIngredient {
                name: "flour".to_string(),
                quantity: Some(250.0),
                unit: Some("g".to_string()),
            }],
        )
        .await
        .unwrap();
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        let entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        assert!(parse_cooklang_full("Stir @salt{%}.\n").is_err());

        store_entry(
            &pool,
            stored.feed_id,
            &entry,
            "https://example.com/cookies.cook",
            Some(stored),
            fetched("Stir @salt{%}.\n"),
        )
        .await
        .unwrap();

        assert_eq!(ingredient_names(&pool, recipe_id).await, vec!["flour"]);
    }

    #[tokio::test]
    async fn an_entry_that_failed_is_fetched_again() {
        let (pool, recipe_id) = seeded_pool().await;
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        let feed_id = stored.feed_id;
        let mut entry = entry_with(crate::crawler::parser::RecipeMetadata::default());
        entry.updated = Some(chrono::Utc::now());
        let store = |id: &str, stored: Option<Recipe>, content: Option<&str>| {
            let pool = pool.clone();
            let mut entry = entry.clone();
            entry.id = id.to_string();
            let fetched = FetchedContent {
                content: content.map(str::to_string),
                etag: content.map(|_| "v1".to_string()),
                last_modified: None,
            };
            async move {
                let url = "https://example.com/a.cook";
                store_entry(&pool, feed_id, &entry, url, stored, fetched).await
            }
        };
        let version = |id: &'static str| {
            let pool = pool.clone();
            async move {
                let recipe = db::recipes::find_by_feed_and_external_id(&pool, feed_id, id)
                    .await
                    .unwrap()
                    .unwrap();
                (recipe.feed_entry_updated.is_some(), recipe.content_etag)
            }
        };

        // The content could not be downloaded.
        let result = store("a", None, None).await.unwrap();
        assert!(matches!(result, ProcessResult::Incomplete(_)));
        assert_eq!(version("a").await, (false, None));

        // The database failed halfway, for a new and for a stored recipe.
        sqlx::query(
            "CREATE TRIGGER fail BEFORE INSERT ON recipe_ingredients
             BEGIN SELECT RAISE(ABORT, 'full'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let text = Some("Mix @flour{}.\n");
        assert!(store("b", None, text).await.is_err());
        assert_eq!(version("b").await, (false, None));
        let external_id = stored.external_id.clone();
        assert!(store(&external_id, Some(stored), text).await.is_err());
        let stored = db::recipes::get_recipe(&pool, recipe_id).await.unwrap();
        assert!(stored.feed_entry_updated.is_none());

        sqlx::query("DROP TRIGGER fail")
            .execute(&pool)
            .await
            .unwrap();
        for id in ["a", "b"] {
            let stored = db::recipes::find_by_feed_and_external_id(&pool, feed_id, id)
                .await
                .unwrap();
            store(id, stored, text).await.unwrap();
            assert_eq!(version(id).await, (true, Some("v1".to_string())));
        }
    }
}
