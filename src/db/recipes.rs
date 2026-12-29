use crate::db::{models::*, DbPool};
use crate::error::{Error, Result};
use crate::utils::limits;
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// Calculate content hash for deduplication
///
/// Hash is based on:
/// - Normalized title (lowercase, trimmed, whitespace collapsed)
/// - Normalized content (cooklang content without comments/formatting)
///
/// This allows us to detect identical recipes even if they come from
/// different feeds or have minor formatting differences.
pub fn calculate_content_hash(title: &str, content: Option<&str>) -> String {
    let mut hasher = Sha256::new();

    // Normalize title
    let normalized_title = normalize_title(title);
    hasher.update(normalized_title.as_bytes());

    // Normalize and hash content if available
    if let Some(content) = content {
        let normalized_content = normalize_cooklang_content(content);
        hasher.update(normalized_content.as_bytes());
    }

    // Return hex string
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Normalize title for consistent hashing
fn normalize_title(title: &str) -> String {
    title
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Normalize cooklang content for consistent hashing
///
/// Removes:
/// - Comments (-- lines and [- ... -] blocks)
/// - Extra whitespace
/// - Empty lines
///
/// Preserves:
/// - Ingredient syntax (@ingredient{})
/// - Cookware syntax (#cookware{})
/// - Timer syntax (~timer{})
/// - Step order and content
fn normalize_cooklang_content(content: &str) -> String {
    let lines: Vec<String> = content
        .lines()
        .filter_map(|line| {
            // Remove inline comments
            let line = line.split("--").next().unwrap_or(line);

            // Trim whitespace
            let line = line.trim();

            // Skip empty lines
            if line.is_empty() {
                return None;
            }

            Some(line.to_string())
        })
        .collect();

    let mut result = strip_block_comments(&lines.join("\n"));

    // Collapse multiple newlines into one
    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }

    result.trim().to_string()
}

/// Remove `[- ... -]` comments, each with the newline right after it.
///
/// Copies forward in a single pass: a file can hold hundreds of thousands of
/// comments, and editing the text in place would cost a pass for each.
fn strip_block_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // Taking a comment out can join `[` and `-` into the start of another.
        let joined = out.ends_with('[') && rest.starts_with('-');
        let start = if joined { Some(0) } else { rest.find("[-") };
        let Some(start) = start else { break };

        // The comment's own `-` can also be the one that ends it: `[-]`.
        let dash = if joined { 0 } else { start + 1 };
        let Some(length) = rest[dash..].find("-]") else {
            break;
        };

        if joined {
            out.pop();
        } else {
            out.push_str(&rest[..start]);
        }
        rest = &rest[dash + length + 2..];
        rest = rest.strip_prefix('\n').unwrap_or(rest);
    }
    out.push_str(rest);
    out
}

/// Check if a recipe with the same content hash already exists
/// Returns the existing recipe if found
pub async fn find_recipe_by_content_hash(
    pool: &DbPool,
    content_hash: &str,
) -> Result<Option<Recipe>> {
    let recipe =
        sqlx::query_as::<_, Recipe>("SELECT * FROM recipes WHERE content_hash = ? LIMIT 1")
            .bind(content_hash)
            .fetch_optional(pool)
            .await?;

    Ok(recipe)
}

/// Get all recipes with the same content hash (duplicates)
pub async fn find_duplicate_recipes(pool: &DbPool, content_hash: &str) -> Result<Vec<Recipe>> {
    let recipes = sqlx::query_as::<_, Recipe>(
        "SELECT * FROM recipes WHERE content_hash = ? ORDER BY created_at ASC",
    )
    .bind(content_hash)
    .fetch_all(pool)
    .await?;

    Ok(recipes)
}

/// The columns of a [`Recipe`] for lists, which show many recipes at once and
/// none of their content: `content` is always `None` in rows read with these.
macro_rules! select_for_list {
    ($rest:literal) => {
        concat!(
            "SELECT id, feed_id, external_id, title, source_url, enclosure_url, ",
            "NULL AS content, summary, servings, total_time_minutes, active_time_minutes, ",
            "difficulty, image_url, published_at, updated_at, indexed_at, created_at, ",
            "content_hash, content_etag, content_last_modified, feed_entry_updated, ",
            "locale, locale_source FROM recipes ",
            $rest
        )
    };
}

/// A title as stored: see [`limits`].
fn stored_title(title: &str) -> Cow<'_, str> {
    limits::shorten(title, limits::MAX_TITLE_CHARS)
}

/// A summary as stored: see [`limits`].
fn stored_summary(summary: &Option<String>) -> Option<Cow<'_, str>> {
    summary
        .as_deref()
        .map(|summary| limits::shorten(summary, limits::MAX_SUMMARY_CHARS))
}

/// An image or source URL as stored: see [`limits`].
fn stored_url(url: &Option<String>) -> Option<&str> {
    url.as_deref().and_then(limits::web_url)
}

/// Create a new recipe
pub async fn create_recipe(pool: &DbPool, new_recipe: &NewRecipe) -> Result<Recipe> {
    let now = Utc::now();

    let recipe = sqlx::query_as::<_, Recipe>(
        r#"
        INSERT INTO recipes (
            feed_id, external_id, title, source_url, enclosure_url,
            content, summary, servings, total_time_minutes, active_time_minutes,
            difficulty, image_url, published_at, updated_at, created_at, content_hash,
            content_etag, content_last_modified, feed_entry_updated, locale, locale_source
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(new_recipe.feed_id)
    .bind(&new_recipe.external_id)
    .bind(stored_title(&new_recipe.title))
    .bind(stored_url(&new_recipe.source_url))
    .bind(&new_recipe.enclosure_url)
    .bind(&new_recipe.content)
    .bind(stored_summary(&new_recipe.summary))
    .bind(new_recipe.servings)
    .bind(new_recipe.total_time_minutes)
    .bind(new_recipe.active_time_minutes)
    .bind(&new_recipe.difficulty)
    .bind(stored_url(&new_recipe.image_url))
    .bind(new_recipe.published_at)
    .bind(now)
    .bind(now)
    .bind(&new_recipe.content_hash)
    .bind(&new_recipe.content_etag)
    .bind(new_recipe.content_last_modified)
    .bind(new_recipe.feed_entry_updated)
    .bind(&new_recipe.locale)
    .bind(&new_recipe.locale_source)
    .fetch_one(pool)
    .await?;

    Ok(recipe)
}

/// Get recipe by ID
pub async fn get_recipe(pool: &DbPool, recipe_id: i64) -> Result<Recipe> {
    let recipe = sqlx::query_as::<_, Recipe>("SELECT * FROM recipes WHERE id = ?")
        .bind(recipe_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Recipe {recipe_id} not found")))?;

    Ok(recipe)
}

/// Get recipe with all details (tags, ingredients, feed info)
pub async fn get_recipe_with_details(pool: &DbPool, recipe_id: i64) -> Result<RecipeWithDetails> {
    let recipe = get_recipe(pool, recipe_id).await?;

    // Get tags
    let tags: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT t.name
        FROM tags t
        JOIN recipe_tags rt ON rt.tag_id = t.id
        WHERE rt.recipe_id = ?
        ORDER BY t.name
        "#,
    )
    .bind(recipe_id)
    .fetch_all(pool)
    .await?;

    // Get ingredients
    let ingredients: Vec<IngredientWithQuantity> = sqlx::query_as(
        r#"
        SELECT i.name, ri.quantity, ri.unit
        FROM ingredients i
        JOIN recipe_ingredients ri ON ri.ingredient_id = i.id
        WHERE ri.recipe_id = ?
        "#,
    )
    .bind(recipe_id)
    .fetch_all(pool)
    .await?;

    // Get feed info
    let feed: FeedInfo = sqlx::query_as("SELECT id, title, author FROM feeds WHERE id = ?")
        .bind(recipe.feed_id)
        .fetch_one(pool)
        .await?;

    Ok(RecipeWithDetails {
        recipe,
        tags,
        ingredients,
        feed,
    })
}

/// Update recipe content
pub async fn update_recipe_content(pool: &DbPool, recipe_id: i64, content: &str) -> Result<()> {
    let now = Utc::now();

    sqlx::query(
        r#"
        UPDATE recipes
        SET content = ?, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(content)
    .bind(now)
    .bind(recipe_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Mark recipe as indexed
pub async fn mark_recipe_indexed(pool: &DbPool, recipe_id: i64) -> Result<()> {
    let now = Utc::now();

    sqlx::query("UPDATE recipes SET indexed_at = ? WHERE id = ?")
        .bind(now)
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// List recipes by feed, without their content
pub async fn list_recipes_by_feed(
    pool: &DbPool,
    feed_id: i64,
    limit: i64,
    offset: i64,
) -> Result<Vec<Recipe>> {
    let recipes = sqlx::query_as::<_, Recipe>(select_for_list!(
        "WHERE feed_id = ? ORDER BY published_at DESC LIMIT ? OFFSET ?"
    ))
    .bind(feed_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok(recipes)
}

/// Count recipes by feed
pub async fn count_recipes_by_feed(pool: &DbPool, feed_id: i64) -> Result<i64> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM recipes WHERE feed_id = ?")
        .bind(feed_id)
        .fetch_one(pool)
        .await?;
    Ok(count.0)
}

/// What a feed's recipes take up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedUsage {
    pub recipes: i64,
    pub content_bytes: i64,
}

/// Count a feed's recipes and the bytes of their content.
pub async fn feed_usage(pool: &DbPool, feed_id: i64) -> Result<FeedUsage> {
    let (recipes, content_bytes) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(OCTET_LENGTH(content)), 0) FROM recipes WHERE feed_id = ?",
    )
    .bind(feed_id)
    .fetch_one(pool)
    .await?;
    Ok(FeedUsage {
        recipes,
        content_bytes,
    })
}

/// Count all recipes
pub async fn count_all_recipes(pool: &DbPool) -> Result<i64> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM recipes")
        .fetch_one(pool)
        .await?;
    Ok(count.0)
}

/// List all recipes with pagination, without their content
pub async fn list_all_recipes(pool: &DbPool, limit: i64, offset: i64) -> Result<Vec<Recipe>> {
    let recipes = sqlx::query_as::<_, Recipe>(select_for_list!(
        "ORDER BY published_at DESC, id DESC LIMIT ? OFFSET ?"
    ))
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok(recipes)
}

/// Delete recipe
pub async fn delete_recipe(pool: &DbPool, recipe_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM recipes WHERE id = ?")
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// List all recipe ids in stable order (for the sitemap)
pub async fn list_recipe_ids(pool: &DbPool) -> Result<Vec<i64>> {
    let rows: Vec<(i64,)> = sqlx::query_as("SELECT id FROM recipes ORDER BY id")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// The recipes with these ids that still exist, without their content, in the
/// order of `ids`.
pub async fn list_recipes_by_ids(pool: &DbPool, ids: &[i64]) -> Result<Vec<Recipe>> {
    let ids_json = serde_json::to_string(ids).map_err(|e| Error::Internal(e.to_string()))?;
    let mut recipes = sqlx::query_as::<_, Recipe>(select_for_list!(
        "WHERE id IN (SELECT value FROM json_each(?))"
    ))
    .bind(ids_json)
    .fetch_all(pool)
    .await?;
    recipes.sort_by_key(|recipe| ids.iter().position(|&id| id == recipe.id));

    Ok(recipes)
}

/// List recently indexed recipes, without their content
pub async fn list_recently_indexed(pool: &DbPool, limit: i64) -> Result<Vec<Recipe>> {
    let recipes = sqlx::query_as::<_, Recipe>(select_for_list!(
        "WHERE indexed_at IS NOT NULL ORDER BY indexed_at DESC LIMIT ?"
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(recipes)
}

/// Get recipe by feed ID and external ID
pub async fn get_recipe_by_external_id(
    pool: &DbPool,
    feed_id: i64,
    external_id: &str,
) -> Result<Recipe> {
    let recipe =
        sqlx::query_as::<_, Recipe>("SELECT * FROM recipes WHERE feed_id = ? AND external_id = ?")
            .bind(feed_id)
            .bind(external_id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "Recipe with external_id '{external_id}' not found in feed {feed_id}"
                ))
            })?;

    Ok(recipe)
}

/// Update recipe
pub async fn update_recipe(pool: &DbPool, recipe_id: i64, update: &UpdateRecipe) -> Result<Recipe> {
    let now = Utc::now();

    let recipe = sqlx::query_as::<_, Recipe>(
        r#"
        UPDATE recipes
        SET title = ?, source_url = ?, content = ?, summary = ?,
            servings = ?, total_time_minutes = ?, active_time_minutes = ?,
            difficulty = ?, image_url = ?, updated_at = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(update.title.as_deref().map(stored_title))
    .bind(stored_url(&update.source_url))
    .bind(&update.content)
    .bind(stored_summary(&update.summary))
    .bind(update.servings)
    .bind(update.total_time_minutes)
    .bind(update.active_time_minutes)
    .bind(&update.difficulty)
    .bind(stored_url(&update.image_url))
    .bind(update.updated_at.unwrap_or(now))
    .bind(recipe_id)
    .fetch_one(pool)
    .await?;

    Ok(recipe)
}

/// Record a recipe's current content hash (used for duplicate detection)
pub async fn set_content_hash(pool: &DbPool, recipe_id: i64, content_hash: &str) -> Result<()> {
    sqlx::query("UPDATE recipes SET content_hash = ? WHERE id = ?")
        .bind(content_hash)
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Store the image of a recipe, or that it has none
pub async fn set_image_url(pool: &DbPool, recipe_id: i64, image_url: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE recipes SET image_url = ? WHERE id = ?")
        .bind(image_url.and_then(limits::web_url))
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Get or create recipe by feed and external ID
pub async fn get_or_create_recipe(pool: &DbPool, new_recipe: &NewRecipe) -> Result<(Recipe, bool)> {
    // Try to find existing recipe
    let existing =
        sqlx::query_as::<_, Recipe>("SELECT * FROM recipes WHERE feed_id = ? AND external_id = ?")
            .bind(new_recipe.feed_id)
            .bind(&new_recipe.external_id)
            .fetch_optional(pool)
            .await?;

    if let Some(recipe) = existing {
        Ok((recipe, false))
    } else {
        let recipe = create_recipe(pool, new_recipe).await?;
        Ok((recipe, true))
    }
}

/// Find existing recipe by feed ID and external ID (for cache checking)
pub async fn find_by_feed_and_external_id(
    pool: &DbPool,
    feed_id: i64,
    external_id: &str,
) -> Result<Option<Recipe>> {
    let recipe =
        sqlx::query_as::<_, Recipe>("SELECT * FROM recipes WHERE feed_id = ? AND external_id = ?")
            .bind(feed_id)
            .bind(external_id)
            .fetch_optional(pool)
            .await?;

    Ok(recipe)
}

/// Update recipe content and caching info
#[allow(clippy::too_many_arguments)]
pub async fn update_recipe_with_content(
    pool: &DbPool,
    recipe_id: i64,
    content: &str,
    content_hash: Option<&str>,
    content_etag: Option<&str>,
    content_last_modified: Option<&chrono::DateTime<chrono::Utc>>,
    feed_entry_updated: Option<&chrono::DateTime<chrono::Utc>>,
    locale: Option<&str>,
    locale_source: Option<&str>,
) -> Result<()> {
    let now = Utc::now();

    sqlx::query(
        r#"
        UPDATE recipes
        SET content = ?, content_hash = ?, content_etag = ?,
            content_last_modified = ?, feed_entry_updated = ?, updated_at = ?,
            locale = ?, locale_source = ?
        WHERE id = ?
        "#,
    )
    .bind(content)
    .bind(content_hash)
    .bind(content_etag)
    .bind(content_last_modified)
    .bind(feed_entry_updated)
    .bind(now)
    .bind(locale)
    .bind(locale_source)
    .bind(recipe_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Remember which version of a feed entry and its file is stored. Until then
/// the next crawl fetches the file again.
pub async fn set_fetched_version(
    pool: &DbPool,
    recipe_id: i64,
    content_etag: Option<&str>,
    content_last_modified: Option<&chrono::DateTime<chrono::Utc>>,
    feed_entry_updated: Option<&chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    sqlx::query(
        "UPDATE recipes
         SET content_etag = ?, content_last_modified = ?, feed_entry_updated = ?
         WHERE id = ?",
    )
    .bind(content_etag)
    .bind(content_last_modified)
    .bind(feed_entry_updated)
    .bind(recipe_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Update just the feed_entry_updated timestamp (for skipped entries)
pub async fn update_feed_entry_timestamp(
    pool: &DbPool,
    recipe_id: i64,
    feed_entry_updated: Option<&chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    sqlx::query("UPDATE recipes SET feed_entry_updated = ? WHERE id = ?")
        .bind(feed_entry_updated)
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Update only a recipe's locale columns.
pub async fn update_recipe_locale(
    pool: &DbPool,
    recipe_id: i64,
    locale: Option<&str>,
    locale_source: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE recipes SET locale = ?, locale_source = ? WHERE id = ?")
        .bind(locale)
        .bind(locale_source)
        .bind(recipe_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Set a recipe's servings, total time and difficulty, all three as given.
pub async fn update_recipe_facts(
    pool: &DbPool,
    recipe_id: i64,
    servings: Option<i64>,
    total_time_minutes: Option<i64>,
    difficulty: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE recipes SET servings = ?, total_time_minutes = ?, difficulty = ? WHERE id = ?",
    )
    .bind(servings)
    .bind(total_time_minutes)
    .bind(difficulty)
    .bind(recipe_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Every distinct locale present in the database with its recipe count,
/// most common first. Used to populate the language filter. Only counts
/// recipes with content: a rebuild (`backfill-locales`) only reindexes
/// recipes with `content IS NOT NULL`, so a NULL-content recipe's locale
/// would promise a filter no rebuilt index can actually serve.
pub async fn list_locales(pool: &DbPool) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT locale, COUNT(*) as count
        FROM recipes
        WHERE locale IS NOT NULL AND content IS NOT NULL
        GROUP BY locale
        ORDER BY count DESC, locale ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Distinct difficulty values (trimmed, lowercased, as the search index
/// stores them) with recipe counts, most common first. `recipes.difficulty`
/// is already restricted to lowercase "easy"/"medium"/"hard" by a `CHECK`
/// constraint (`migrations/001_init.sql:32`) and by
/// `recipe_facts::allowed_difficulty`; `LOWER(TRIM(...))` is a defensive
/// no-op kept so this stays correct if that guarantee ever loosens. Only
/// counts recipes with content, for the same reason as [`list_locales`].
pub async fn list_difficulties(pool: &DbPool) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT LOWER(TRIM(difficulty)) AS name, COUNT(*) AS count
        FROM recipes
        WHERE difficulty IS NOT NULL AND TRIM(difficulty) <> '' AND content IS NOT NULL
        GROUP BY LOWER(TRIM(difficulty))
        ORDER BY count DESC, name ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{feeds, init_pool, run_migrations};

    /// How comments used to be removed, one pass over the text for each. Stored
    /// hashes were made with it; it panicked on some non-ASCII text.
    fn strip_block_comments_one_by_one(text: &str) -> String {
        let mut result = text.to_string();
        while let Some(start) = result.find("[-") {
            let Some(length) = result[start..].find("-]") else {
                break;
            };
            let end = start + length + 2;
            let newline = usize::from(result[end..].starts_with('\n'));
            result.replace_range(start..end + newline, "");
            result = result.trim().to_string();
        }
        result
    }

    #[test]
    fn comments_are_removed_as_they_always_were() {
        // Every text of up to 8 of these characters.
        const ALPHABET: [char; 5] = ['[', '-', ']', '\n', 'a'];
        for length in 0..=8u32 {
            for mut n in 0..5usize.pow(length) {
                let mut text = String::new();
                for _ in 0..length {
                    text.push(ALPHABET[n % 5]);
                    n /= 5;
                }
                assert_eq!(
                    strip_block_comments(&text).trim(),
                    strip_block_comments_one_by_one(&text).trim(),
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn comments_next_to_multi_byte_characters_are_removed() {
        assert_eq!(normalize_cooklang_content("[-é-]é\nfoo"), "é\nfoo");
        assert_eq!(normalize_cooklang_content("é[-a-]é\nfoo"), "éé\nfoo");
        assert_eq!(normalize_cooklang_content("é[-]ü\nfoo"), "éü\nfoo");
        assert_eq!(normalize_cooklang_content("Öl\n[- 油 -]\nfoo"), "Öl\nfoo");
    }

    /// Hundreds of thousands of comments: this only finishes in reasonable time
    /// if a comment does not cost a pass over the whole text.
    #[test]
    fn removing_comments_is_linear() {
        let content = format!("Stir{}.", "[-]".repeat(1_700_000));
        assert_eq!(normalize_cooklang_content(&content), "Stir.");
    }
    use sqlx::SqlitePool;

    #[tokio::test]
    async fn test_recipe_crud() {
        let pool = init_pool("sqlite::memory:").await.unwrap();
        run_migrations(&pool).await.unwrap();

        // Create a feed first
        let feed = feeds::create_feed(
            &pool,
            &NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Test Feed".to_string()),
            },
        )
        .await
        .unwrap();

        // Create recipe
        let new_recipe = NewRecipe {
            feed_id: feed.id,
            external_id: "recipe-1".to_string(),
            title: "Test Recipe".to_string(),
            source_url: Some("https://example.com/recipe-1".to_string()),
            enclosure_url: "https://example.com/recipe-1.cook".to_string(),
            content: Some(">> servings: 4\nTest content".to_string()),
            summary: Some("A test recipe".to_string()),
            servings: Some(4),
            total_time_minutes: Some(30),
            active_time_minutes: Some(15),
            difficulty: Some("easy".to_string()),
            image_url: None,
            published_at: Some(Utc::now()),
            content_hash: None,
            content_etag: None,
            content_last_modified: None,
            feed_entry_updated: None,
            locale: None,
            locale_source: None,
        };

        let recipe = create_recipe(&pool, &new_recipe).await.unwrap();
        assert_eq!(recipe.title, new_recipe.title);

        // Get recipe
        let retrieved = get_recipe(&pool, recipe.id).await.unwrap();
        assert_eq!(retrieved.id, recipe.id);

        // Update content
        update_recipe_content(&pool, recipe.id, "Updated content")
            .await
            .unwrap();

        // Delete
        delete_recipe(&pool, recipe.id).await.unwrap();
    }

    #[test]
    fn test_normalize_title() {
        assert_eq!(normalize_title("  Chocolate   Cake  "), "chocolate cake");
        assert_eq!(normalize_title("CHOCOLATE CAKE"), "chocolate cake");
        assert_eq!(normalize_title("Chocolate\tCake"), "chocolate cake");
    }

    #[test]
    fn test_same_content_produces_same_hash() {
        let content1 = ">> ingredients\n@flour{500%g}\n@sugar{200%g}\n\n>> steps\nMix ingredients.";
        let content2 = ">> ingredients\n@flour{500%g}\n@sugar{200%g}\n\n>> steps\nMix ingredients.";

        let hash1 = calculate_content_hash("Chocolate Cake", Some(content1));
        let hash2 = calculate_content_hash("Chocolate Cake", Some(content2));

        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_whitespace_differences_produce_same_hash() {
        let content1 = "@flour{500%g}\n@sugar{200%g}";
        let content2 = "@flour{500%g}  \n  @sugar{200%g}";

        let hash1 = calculate_content_hash("Cake", Some(content1));
        let hash2 = calculate_content_hash("Cake", Some(content2));

        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_comments_dont_affect_hash() {
        let content1 = "@flour{500%g}\n-- This is a comment\n@sugar{200%g}";
        let content2 = "@flour{500%g}\n@sugar{200%g}";

        let hash1 = calculate_content_hash("Cake", Some(content1));
        let hash2 = calculate_content_hash("Cake", Some(content2));

        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_different_content_produces_different_hash() {
        let content1 = "@flour{500%g}";
        let content2 = "@flour{600%g}";

        let hash1 = calculate_content_hash("Cake", Some(content1));
        let hash2 = calculate_content_hash("Cake", Some(content2));

        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_title_case_differences_produce_same_hash() {
        let content = "@flour{500%g}";

        let hash1 = calculate_content_hash("Chocolate Cake", Some(content));
        let hash2 = calculate_content_hash("CHOCOLATE CAKE", Some(content));
        let hash3 = calculate_content_hash("chocolate cake", Some(content));

        assert_eq!(hash1, hash2);
        assert_eq!(hash2, hash3);
    }

    #[test]
    fn test_block_comments_dont_affect_hash() {
        let content1 = "@flour{500%g}\n[- This is a block comment -]\n@sugar{200%g}";
        let content2 = "@flour{500%g}\n@sugar{200%g}";

        let hash1 = calculate_content_hash("Cake", Some(content1));
        let hash2 = calculate_content_hash("Cake", Some(content2));

        assert_eq!(hash1, hash2);
    }

    #[tokio::test]
    async fn test_create_and_update_recipe_locale() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let feed = crate::db::feeds::create_feed(
            &pool,
            &crate::db::models::NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Test Feed".to_string()),
            },
        )
        .await
        .unwrap();

        let new_recipe = NewRecipe {
            feed_id: feed.id,
            external_id: "recipe-1".to_string(),
            title: "Pfannkuchen".to_string(),
            source_url: None,
            enclosure_url: "https://example.com/recipe.cook".to_string(),
            content: Some("Mehl und Wasser verrühren.".to_string()),
            summary: None,
            servings: None,
            total_time_minutes: None,
            active_time_minutes: None,
            difficulty: None,
            image_url: None,
            published_at: None,
            content_hash: None,
            content_etag: None,
            content_last_modified: None,
            feed_entry_updated: None,
            locale: Some("de".to_string()),
            locale_source: Some("detected".to_string()),
        };

        let recipe = create_recipe(&pool, &new_recipe).await.unwrap();
        assert_eq!(recipe.locale.as_deref(), Some("de"));
        assert_eq!(recipe.locale_source.as_deref(), Some("detected"));

        // An author-declared locale overwrites the detected one.
        update_recipe_locale(&pool, recipe.id, Some("fr"), Some("declared"))
            .await
            .unwrap();

        let updated = get_recipe(&pool, recipe.id).await.unwrap();
        assert_eq!(updated.locale.as_deref(), Some("fr"));
        assert_eq!(updated.locale_source.as_deref(), Some("declared"));

        // list_locales reports what is in the database.
        let locales = list_locales(&pool).await.unwrap();
        assert_eq!(locales, vec![("fr".to_string(), 1)]);
    }

    #[tokio::test]
    async fn test_update_with_content_rederives_locale() {
        // Locale is derived from content: a content update recomputes it, and an
        // update that resolves to nothing clears it rather than leaving a stale value.
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let feed = feeds::create_feed(
            &pool,
            &NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Test Feed".to_string()),
            },
        )
        .await
        .unwrap();

        let recipe = create_recipe(
            &pool,
            &NewRecipe {
                feed_id: feed.id,
                external_id: "recipe-1".to_string(),
                title: "Pfannkuchen".to_string(),
                source_url: None,
                enclosure_url: "https://example.com/recipe.cook".to_string(),
                content: Some("Mehl und Wasser verrühren.".to_string()),
                summary: None,
                servings: None,
                total_time_minutes: None,
                active_time_minutes: None,
                difficulty: None,
                image_url: None,
                published_at: None,
                content_hash: None,
                content_etag: None,
                content_last_modified: None,
                feed_entry_updated: None,
                locale: Some("de".to_string()),
                locale_source: Some("detected".to_string()),
            },
        )
        .await
        .unwrap();

        assert_eq!(recipe.locale.as_deref(), Some("de"));
        assert_eq!(recipe.locale_source.as_deref(), Some("detected"));

        // New content resolves to a new locale, which is carried through.
        update_recipe_with_content(
            &pool,
            recipe.id,
            "Mélanger la farine et l'eau.",
            None,
            None,
            None,
            None,
            Some("fr"),
            Some("declared"),
        )
        .await
        .unwrap();

        let updated = get_recipe(&pool, recipe.id).await.unwrap();
        assert_eq!(updated.locale.as_deref(), Some("fr"));
        assert_eq!(updated.locale_source.as_deref(), Some("declared"));

        // Content whose locale cannot be resolved clears the columns: we no longer
        // know the locale, so NULL is recorded rather than a stale guess.
        update_recipe_with_content(&pool, recipe.id, "???", None, None, None, None, None, None)
            .await
            .unwrap();

        let cleared = get_recipe(&pool, recipe.id).await.unwrap();
        assert_eq!(cleared.locale, None);
        assert_eq!(cleared.locale_source, None);
    }

    #[tokio::test]
    async fn test_list_locales_orders_by_count_then_alphabetically() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let feed = feeds::create_feed(
            &pool,
            &NewFeed {
                url: "https://example.com/feed.xml".to_string(),
                title: Some("Test Feed".to_string()),
            },
        )
        .await
        .unwrap();

        // en x3, then de x2 and fr x2 (a tie), plus one recipe with no locale at all.
        let locales = [
            Some("en"),
            Some("en"),
            Some("en"),
            Some("fr"),
            Some("fr"),
            Some("de"),
            Some("de"),
            None,
        ];

        for (i, locale) in locales.iter().enumerate() {
            create_recipe(
                &pool,
                &NewRecipe {
                    feed_id: feed.id,
                    external_id: format!("recipe-{i}"),
                    title: format!("Recipe {i}"),
                    source_url: None,
                    enclosure_url: format!("https://example.com/recipe-{i}.cook"),
                    // Non-NULL so this recipe counts (`content IS NOT NULL`,
                    // matching what a rebuild would index).
                    content: Some(format!("Content {i}")),
                    summary: None,
                    servings: None,
                    total_time_minutes: None,
                    active_time_minutes: None,
                    difficulty: None,
                    image_url: None,
                    published_at: None,
                    content_hash: None,
                    content_etag: None,
                    content_last_modified: None,
                    feed_entry_updated: None,
                    locale: locale.map(|l| l.to_string()),
                    locale_source: locale.map(|_| "detected".to_string()),
                },
            )
            .await
            .unwrap();
        }

        // A locale with NULL content: a rebuild (`backfill-locales`) never
        // indexes it, so it must not appear in the count either.
        create_recipe(
            &pool,
            &NewRecipe {
                feed_id: feed.id,
                external_id: "recipe-unindexed".to_string(),
                title: "Recipe unindexed".to_string(),
                source_url: None,
                enclosure_url: "https://example.com/recipe-unindexed.cook".to_string(),
                content: None,
                summary: None,
                servings: None,
                total_time_minutes: None,
                active_time_minutes: None,
                difficulty: None,
                image_url: None,
                published_at: None,
                content_hash: None,
                content_etag: None,
                content_last_modified: None,
                feed_entry_updated: None,
                locale: Some("es".to_string()),
                locale_source: Some("detected".to_string()),
            },
        )
        .await
        .unwrap();

        // Most common first; ties broken alphabetically; NULL locales
        // excluded; the NULL-content "es" recipe excluded too.
        let listed = list_locales(&pool).await.unwrap();
        assert!(!listed.iter().any(|(code, _)| code == "es"));
        assert_eq!(
            listed,
            vec![
                ("en".to_string(), 3),
                ("de".to_string(), 2),
                ("fr".to_string(), 2),
            ]
        );
    }
}
