use crate::utils::catch_panic;
use crate::{
    crawler::{CrawlResult, Crawler},
    db, Error, Result,
};
use sqlx::SqlitePool;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

/// Background scheduler for feed crawling
pub struct Scheduler {
    pool: SqlitePool,
    crawler: Arc<Crawler>,
    interval_seconds: u64,
}

impl Scheduler {
    /// Create a new scheduler
    pub fn new(pool: SqlitePool, crawler: Arc<Crawler>, interval_seconds: u64) -> Self {
        Self {
            pool,
            crawler,
            interval_seconds,
        }
    }

    /// Start the scheduler in the background
    pub fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!(
                "Crawler scheduler started with interval: {}s",
                self.interval_seconds
            );

            let mut ticker = interval(Duration::from_secs(self.interval_seconds));

            loop {
                ticker.tick().await;

                debug!("Scheduler tick: checking feeds for updates");

                if let Err(e) = self.process_feeds().await {
                    error!("Error processing feeds: {}", e);
                }

                // Publishers can bring new tag and ingredient names on every
                // crawl; without this the ones no recipe uses any more pile up.
                if let Err(e) = self.cleanup_unused_tags().await {
                    error!("Error cleaning up unused tags: {}", e);
                }
                if let Err(e) = self.cleanup_unused_ingredients().await {
                    error!("Error cleaning up unused ingredients: {}", e);
                }
            }
        })
    }

    /// Process all active feeds with batched pagination to avoid memory issues
    async fn process_feeds(&self) -> Result<()> {
        const BATCH_SIZE: i64 = 50;
        let mut offset = 0;
        let mut total_success = 0;
        let mut total_errors = 0;
        let mut total_feeds = 0;

        loop {
            // Fetch feeds in batches. This includes feeds currently in `error`:
            // failures are usually transient, and skipping them would make a
            // single bad response permanent.
            let feeds = db::feeds::list_crawlable_feeds(&self.pool, BATCH_SIZE, offset).await?;

            if feeds.is_empty() {
                break;
            }

            let batch_size = feeds.len();
            total_feeds += batch_size;

            debug!(
                "Processing batch of {} feeds (offset: {})",
                batch_size, offset
            );

            let mut success_count = 0;
            let mut error_count = 0;

            for feed in feeds {
                match self.crawl_isolated(&feed).await {
                    Ok(result) => {
                        success_count += 1;
                        debug!(
                            "Successfully processed feed {}: {} new, {} updated, {} skipped",
                            feed.url,
                            result.new_recipes,
                            result.updated_recipes,
                            result.skipped_recipes
                        );
                    }
                    Err(e) => {
                        error_count += 1;
                        warn!("Error processing feed {}: {}", feed.url, e);
                    }
                }
            }

            total_success += success_count;
            total_errors += error_count;

            info!(
                "Batch complete: {} success, {} errors (batch offset: {})",
                success_count, error_count, offset
            );

            offset += BATCH_SIZE;

            // If we got fewer feeds than the batch size, we've reached the end
            if (batch_size as i64) < BATCH_SIZE {
                break;
            }
        }

        info!(
            "Feed processing complete: {} total feeds, {} success, {} errors",
            total_feeds, total_success, total_errors
        );

        Ok(())
    }

    /// Crawl one feed. A panic counts as this feed's failure, so it cannot stop
    /// the crawling of the others.
    async fn crawl_isolated(&self, feed: &db::models::Feed) -> Result<CrawlResult> {
        match catch_panic(self.crawler.crawl_feed(&self.pool, &feed.url)).await {
            Ok(result) => result,
            Err(panic) => {
                error!("Crawling {} panicked: {}", feed.url, panic);
                db::feeds::increment_error_count(&self.pool, feed.id).await?;
                db::feeds::update_feed_status(
                    &self.pool,
                    feed.id,
                    "error",
                    feed.error_count + 1,
                    Some("Internal error while processing the feed".to_string()),
                )
                .await?;
                Err(Error::Internal("crawl panicked".to_string()))
            }
        }
    }

    /// Clean up unused tags
    pub async fn cleanup_unused_tags(&self) -> Result<()> {
        info!("Starting cleanup of unused tags");

        let deleted = db::tags::delete_unused_tags(&self.pool).await?;

        info!("Deleted {} unused tags", deleted);

        Ok(())
    }

    /// Clean up unused ingredients once there are many. A few are left alone:
    /// they are part of the ingredient total the site shows.
    pub async fn cleanup_unused_ingredients(&self) -> Result<()> {
        const TOLERATED: i64 = 10_000;
        if db::ingredients::count_unused_ingredients(&self.pool).await? <= TOLERATED {
            return Ok(());
        }

        info!("Starting cleanup of unused ingredients");

        let deleted = db::ingredients::delete_unused_ingredients(&self.pool).await?;

        info!("Deleted {} unused ingredients", deleted);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CrawlerConfig;

    #[tokio::test]
    async fn each_cycle_deletes_the_tags_no_recipe_uses() {
        let pool = db::init_pool("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let insert_ingredients =
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
             INSERT INTO ingredients (name) SELECT ? || i FROM n";
        sqlx::query(insert_ingredients)
            .bind("a")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tags (name) VALUES ('left over')")
            .execute(&pool)
            .await
            .unwrap();

        // No feeds, so the cycle makes no requests.
        let crawler = Crawler::new(CrawlerConfig {
            interval_seconds: 3600,
            max_feed_size: 5_242_880,
            max_recipe_size: 1_048_576,
            rate_limit: 1,
            user_agent: "TestBot/1.0".to_string(),
        })
        .unwrap();
        let scheduler = Arc::new(Scheduler::new(pool.clone(), Arc::new(crawler), 3600));

        // Unused ingredients are only cleaned up once there are many.
        let count = || db::ingredients::count_ingredients(&pool);
        scheduler.cleanup_unused_ingredients().await.unwrap();
        assert_eq!(count().await.unwrap(), 10_000);
        sqlx::query(insert_ingredients)
            .bind("b")
            .execute(&pool)
            .await
            .unwrap();
        scheduler.cleanup_unused_ingredients().await.unwrap();
        assert_eq!(count().await.unwrap(), 0);

        let handle = scheduler.start();

        let cleaned = tokio::time::timeout(Duration::from_secs(10), async {
            while db::tags::count_tags(&pool).await.unwrap() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        handle.abort();
        assert!(cleaned.is_ok(), "the unused tag was not deleted");
    }
}
