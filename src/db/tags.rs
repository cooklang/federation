use crate::db::{models::Tag, DbPool};
use crate::error::Result;

/// Most tags kept for one recipe.
pub const MAX_TAGS_PER_RECIPE: usize = 50;

/// Longest tag kept, in characters.
pub const MAX_TAG_CHARS: usize = 64;

/// The first [`MAX_TAGS_PER_RECIPE`] distinct tags, leaving out any longer than
/// [`MAX_TAG_CHARS`]. Tags come from publishers, who can list any number of them.
pub fn cap_tags<T: AsRef<str>>(tags: impl IntoIterator<Item = T>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.as_ref();
        if tag.chars().count() > MAX_TAG_CHARS || kept.iter().any(|k| k == tag) {
            continue;
        }
        kept.push(tag.to_string());
        if kept.len() == MAX_TAGS_PER_RECIPE {
            break;
        }
    }
    kept
}

/// Get tags for a recipe
pub async fn get_recipe_tags(pool: &DbPool, recipe_id: i64) -> Result<Vec<Tag>> {
    let tags = sqlx::query_as::<_, Tag>(
        r#"
        SELECT t.*
        FROM tags t
        JOIN recipe_tags rt ON rt.tag_id = t.id
        WHERE rt.recipe_id = ?
        ORDER BY t.name
        "#,
    )
    .bind(recipe_id)
    .fetch_all(pool)
    .await?;

    Ok(tags)
}

/// Get tag names for a recipe (convenience function for API)
pub async fn get_tags_for_recipe(pool: &DbPool, recipe_id: i64) -> Result<Vec<String>> {
    let tags = get_recipe_tags(pool, recipe_id).await?;
    Ok(tags.into_iter().map(|t| t.name).collect())
}

/// Get tags for multiple recipes in a single query (batch loading to avoid N+1)
pub async fn get_tags_for_recipes(
    pool: &DbPool,
    recipe_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<String>>> {
    use std::collections::HashMap;

    if recipe_ids.is_empty() {
        return Ok(HashMap::new());
    }

    // Build query with IN clause
    let placeholders = recipe_ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(",");

    let query_str = format!(
        r#"
        SELECT rt.recipe_id, t.name
        FROM recipe_tags rt
        JOIN tags t ON rt.tag_id = t.id
        WHERE rt.recipe_id IN ({placeholders})
        ORDER BY rt.recipe_id, t.name
        "#
    );

    let mut query = sqlx::query_as::<_, (i64, String)>(&query_str);
    for id in recipe_ids {
        query = query.bind(id);
    }

    let results: Vec<(i64, String)> = query.fetch_all(pool).await?;

    // Group tags by recipe_id
    let mut tags_map: HashMap<i64, Vec<String>> = HashMap::new();
    for (recipe_id, tag_name) in results {
        tags_map.entry(recipe_id).or_default().push(tag_name);
    }

    // Ensure all recipe_ids have an entry (even if empty)
    for &recipe_id in recipe_ids {
        tags_map.entry(recipe_id).or_default();
    }

    Ok(tags_map)
}

/// Count total tags
pub async fn count_tags(pool: &DbPool) -> Result<i64> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tags")
        .fetch_one(pool)
        .await?;
    Ok(count.0)
}

/// Get all tags with usage count
pub async fn get_tags_with_count(pool: &DbPool) -> Result<Vec<(String, i64)>> {
    let tags: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT t.name, COUNT(rt.recipe_id) as count
        FROM tags t
        LEFT JOIN recipe_tags rt ON rt.tag_id = t.id
        GROUP BY t.id, t.name
        ORDER BY count DESC, t.name
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(tags)
}

/// Set recipe tags (replaces existing tags), normalized to trimmed lowercase
/// and limited by [`cap_tags`]. This is the only place tags are written.
pub async fn set_recipe_tags(pool: &DbPool, recipe_id: i64, tag_names: &[String]) -> Result<()> {
    let names = cap_tags(tag_names.iter().map(|name| name.trim().to_lowercase()));

    // In one transaction, so `delete_unused_tags` never sees a new tag before
    // the recipe is linked to it.
    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM recipe_tags WHERE recipe_id = ?")
        .bind(recipe_id)
        .execute(&mut *tx)
        .await?;

    for name in &names {
        sqlx::query("INSERT OR IGNORE INTO tags (name) VALUES (?)")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO recipe_tags (recipe_id, tag_id) SELECT ?, id FROM tags WHERE name = ?",
        )
        .bind(recipe_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(())
}

/// Delete tags that aren't associated with any recipes
pub async fn delete_unused_tags(pool: &DbPool) -> Result<i64> {
    let result = sqlx::query(
        r#"
        DELETE FROM tags
        WHERE id NOT IN (SELECT DISTINCT tag_id FROM recipe_tags)
        "#,
    )
    .execute(pool)
    .await?;

    Ok(result.rows_affected() as i64)
}

/// The `limit` most used tags with their recipe counts, most used first.
/// Tags no recipe uses are left out. Only counts recipes with content: a
/// rebuild (`backfill-locales`) only reindexes recipes with
/// `content IS NOT NULL`, so a NULL-content recipe's tags would promise a
/// filter no rebuilt index can actually serve.
pub async fn top_tags(pool: &DbPool, limit: i64) -> Result<Vec<(String, i64)>> {
    let tags: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT t.name, COUNT(rt.recipe_id) AS count
        FROM tags t
        JOIN recipe_tags rt ON rt.tag_id = t.id
        JOIN recipes r ON r.id = rt.recipe_id
        WHERE r.content IS NOT NULL
        GROUP BY t.id, t.name
        ORDER BY count DESC, t.name
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(tags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{NewFeed, NewRecipe};
    use crate::db::{feeds, init_pool, recipes, run_migrations};
    use chrono::Utc;

    async fn pool_with_recipe() -> (DbPool, i64) {
        let pool = init_pool("sqlite::memory:").await.unwrap();
        run_migrations(&pool).await.unwrap();

        // Create feed and recipe
        let feed = feeds::create_feed(
            &pool,
            &NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Test Feed".to_string()),
            },
        )
        .await
        .unwrap();

        let recipe = recipes::create_recipe(
            &pool,
            &NewRecipe {
                feed_id: feed.id,
                external_id: "recipe-1".to_string(),
                title: "Test Recipe".to_string(),
                source_url: None,
                enclosure_url: "https://example.com/recipe-1.cook".to_string(),
                content: None,
                summary: None,
                servings: None,
                total_time_minutes: None,
                active_time_minutes: None,
                difficulty: None,
                image_url: None,
                published_at: Some(Utc::now()),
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

        (pool, recipe.id)
    }

    #[tokio::test]
    async fn test_tags() {
        let (pool, recipe_id) = pool_with_recipe().await;

        // Add tags
        set_recipe_tags(
            &pool,
            recipe_id,
            &["dessert".to_string(), "cookies".to_string()],
        )
        .await
        .unwrap();

        // Get tags
        let tags = get_recipe_tags(&pool, recipe_id).await.unwrap();
        assert_eq!(tags.len(), 2);

        // Tags should be normalized
        assert!(tags.iter().any(|t| t.name == "dessert"));
        assert!(tags.iter().any(|t| t.name == "cookies"));
    }

    #[tokio::test]
    async fn stored_tags_are_capped_in_number_and_length() {
        let (pool, recipe_id) = pool_with_recipe().await;

        // Characters are counted, not bytes: "é" is two bytes.
        let longest = "é".repeat(MAX_TAG_CHARS);
        let mut names = vec![
            "é".repeat(MAX_TAG_CHARS + 1),
            longest.clone(),
            " Soup ".to_string(),
            "soup".to_string(),
        ];
        names.extend((0..100_000).map(|i| format!("tag{i}")));
        set_recipe_tags(&pool, recipe_id, &names).await.unwrap();

        let mut expected = vec![longest, "soup".to_string()];
        expected.extend((0..MAX_TAGS_PER_RECIPE - 2).map(|i| format!("tag{i}")));
        expected.sort();
        assert_eq!(
            get_tags_for_recipe(&pool, recipe_id).await.unwrap(),
            expected
        );
        // Nothing beyond the cap reaches the `tags` table either.
        assert_eq!(count_tags(&pool).await.unwrap(), expected.len() as i64);
    }

    #[tokio::test]
    async fn setting_tags_replaces_the_old_ones() {
        let (pool, recipe_id) = pool_with_recipe().await;

        for names in [["dessert", "quick"], ["quick", "vegan"]] {
            set_recipe_tags(&pool, recipe_id, &names.map(String::from))
                .await
                .unwrap();
            assert_eq!(get_tags_for_recipe(&pool, recipe_id).await.unwrap(), names);
        }

        assert_eq!(delete_unused_tags(&pool).await.unwrap(), 1);
        assert_eq!(count_tags(&pool).await.unwrap(), 2);
    }
}
