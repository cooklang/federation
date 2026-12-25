use crate::db::{models::*, DbPool};
use crate::error::Result;

/// Normalize ingredient name (lowercase, trim, handle plurals)
pub fn normalize_ingredient(name: &str) -> String {
    let normalized = name.trim().to_lowercase();

    // Simple plural handling - can be expanded
    // For now, just normalize to lowercase
    normalized
}

/// Most ingredients stored for one recipe.
pub const MAX_INGREDIENTS_PER_RECIPE: usize = 500;

/// Longest ingredient name stored, in characters.
pub const MAX_INGREDIENT_CHARS: usize = 200;

/// Get ingredients for a recipe
pub async fn get_recipe_ingredients(
    pool: &DbPool,
    recipe_id: i64,
) -> Result<Vec<IngredientWithQuantity>> {
    let ingredients = sqlx::query_as::<_, IngredientWithQuantity>(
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

    Ok(ingredients)
}

/// Get ingredients for a recipe (alias for convenience)
pub async fn get_ingredients_for_recipe(
    pool: &DbPool,
    recipe_id: i64,
) -> Result<Vec<IngredientWithQuantity>> {
    get_recipe_ingredients(pool, recipe_id).await
}

/// Count total ingredients
pub async fn count_ingredients(pool: &DbPool) -> Result<i64> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM ingredients")
        .fetch_one(pool)
        .await?;
    Ok(count.0)
}

/// Get all ingredients with usage count
pub async fn get_ingredients_with_count(pool: &DbPool) -> Result<Vec<(String, i64)>> {
    let ingredients: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT i.name, COUNT(ri.recipe_id) as count
        FROM ingredients i
        LEFT JOIN recipe_ingredients ri ON ri.ingredient_id = i.id
        GROUP BY i.id, i.name
        ORDER BY count DESC, i.name
        LIMIT 1000
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(ingredients)
}

/// The ingredients that are stored out of a recipe's list, with the names they
/// are stored under. Leaves out names longer than [`MAX_INGREDIENT_CHARS`] and
/// anything past the first [`MAX_INGREDIENTS_PER_RECIPE`], because publishers
/// write both.
pub fn storable_ingredients(
    ingredients: &[RecipeIngredient],
) -> impl Iterator<Item = (String, &RecipeIngredient)> {
    ingredients
        .iter()
        .filter(|ingredient| ingredient.name.chars().count() <= MAX_INGREDIENT_CHARS)
        .take(MAX_INGREDIENTS_PER_RECIPE)
        .map(|ingredient| (normalize_ingredient(&ingredient.name), ingredient))
}

/// Set recipe ingredients (replaces existing ingredients) to the
/// [`storable_ingredients`]. The recipe page reads its list from the `.cook`
/// text; these rows are for the ingredient filters.
pub async fn set_recipe_ingredients(
    pool: &DbPool,
    recipe_id: i64,
    ingredients: &[crate::db::models::RecipeIngredient],
) -> Result<()> {
    // In one transaction, so `delete_unused_ingredients` never sees a new name
    // before the recipe is linked to it.
    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM recipe_ingredients WHERE recipe_id = ?")
        .bind(recipe_id)
        .execute(&mut *tx)
        .await?;

    for (name, ingredient) in storable_ingredients(ingredients) {
        // Recipes are stored concurrently, so another may add the name first.
        sqlx::query("INSERT OR IGNORE INTO ingredients (name) VALUES (?)")
            .bind(&name)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"
            INSERT OR REPLACE INTO recipe_ingredients (recipe_id, ingredient_id, quantity, unit)
            SELECT ?, id, ?, ? FROM ingredients WHERE name = ?
            "#,
        )
        .bind(recipe_id)
        .bind(ingredient.quantity)
        .bind(&ingredient.unit)
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(())
}

/// Store the ingredients of a recipe's parsed Cooklang content, replacing the
/// ones stored for it. Content that lists no ingredients leaves the stored
/// ones as they are. Shared by the GitHub indexer and the feed crawler so
/// both fill the ingredient filters the same way.
pub async fn store_parsed_ingredients(
    pool: &DbPool,
    recipe_id: i64,
    parsed: &crate::indexer::ParsedRecipeData,
) -> Result<()> {
    let ingredients = parsed.ingredient_rows();
    if !ingredients.is_empty() {
        set_recipe_ingredients(pool, recipe_id, &ingredients).await?;
    }
    Ok(())
}

/// Count ingredients that aren't associated with any recipes
pub async fn count_unused_ingredients(pool: &DbPool) -> Result<i64> {
    let (count,) = sqlx::query_as(
        r#"
        SELECT COUNT(*) FROM ingredients
        WHERE id NOT IN (SELECT ingredient_id FROM recipe_ingredients)
        "#,
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Delete ingredients that aren't associated with any recipes
pub async fn delete_unused_ingredients(pool: &DbPool) -> Result<i64> {
    let result = sqlx::query(
        r#"
        DELETE FROM ingredients
        WHERE id NOT IN (SELECT DISTINCT ingredient_id FROM recipe_ingredients)
        "#,
    )
    .execute(pool)
    .await?;

    Ok(result.rows_affected() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{NewFeed, NewRecipe, RecipeIngredient};
    use crate::db::{feeds, init_pool, recipes, run_migrations};
    use chrono::Utc;

    #[tokio::test]
    async fn test_ingredients() {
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

        // Add ingredients
        let ingredients = vec![
            RecipeIngredient {
                name: "Flour".to_string(),
                quantity: Some(300.0),
                unit: Some("g".to_string()),
            },
            RecipeIngredient {
                name: "Butter".to_string(),
                quantity: Some(200.0),
                unit: Some("g".to_string()),
            },
        ];

        set_recipe_ingredients(&pool, recipe.id, &ingredients)
            .await
            .unwrap();

        // Get ingredients
        let retrieved = get_recipe_ingredients(&pool, recipe.id).await.unwrap();
        assert_eq!(retrieved.len(), 2);

        // Ingredients should be normalized
        assert!(retrieved.iter().any(|i| i.name == "flour"));
        assert!(retrieved.iter().any(|i| i.name == "butter"));

        // Only so many are stored, and none with an endless name.
        let mut many: Vec<_> = (0..MAX_INGREDIENTS_PER_RECIPE + 10)
            .map(|n| RecipeIngredient {
                name: format!("spice {n}"),
                quantity: None,
                unit: None,
            })
            .collect();
        many[0].name = "x".repeat(MAX_INGREDIENT_CHARS + 1);
        set_recipe_ingredients(&pool, recipe.id, &many)
            .await
            .unwrap();
        let stored = get_recipe_ingredients(&pool, recipe.id).await.unwrap();
        assert_eq!(stored.len(), MAX_INGREDIENTS_PER_RECIPE);
        assert!(stored.iter().all(|i| i.name.starts_with("spice")));
    }
}
