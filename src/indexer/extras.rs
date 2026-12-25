//! Inputs to a search document that live outside the `recipes` row, and the
//! shared "load everything and (re)index these recipes" path.

use crate::db::{self, models::Recipe, DbPool};
use crate::error::{Error, Result};
use crate::indexer::plain_text::instructions_text;
use crate::indexer::search::SearchIndex;
use crate::utils::run_blocking;

/// Everything indexed alongside a recipe row that comes from other tables:
/// its GitHub file path, tag and ingredient names, and its feed's title.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexExtras {
    pub file_path: Option<String>,
    pub tags: Vec<String>,
    pub ingredients: Vec<String>,
    pub feed_title: Option<String>,
}

impl IndexExtras {
    /// Load a recipe's extras from the database.
    pub async fn load(pool: &DbPool, recipe: &Recipe) -> Result<Self> {
        let file_path = db::github::get_github_recipe_by_recipe_id(pool, recipe.id)
            .await?
            .map(|github_recipe| github_recipe.file_path);
        let tags = db::tags::get_tags_for_recipe(pool, recipe.id).await?;
        let ingredients = db::ingredients::get_ingredients_for_recipe(pool, recipe.id)
            .await?
            .into_iter()
            .map(|ingredient| ingredient.name)
            .collect();
        let feed_title = match db::feeds::get_feed(pool, recipe.feed_id).await {
            Ok(feed) => feed.title,
            Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        };

        Ok(Self {
            file_path,
            tags,
            ingredients,
            feed_title,
        })
    }
}

/// (Re)index the given recipes with their tags, ingredients, file path and
/// feed title, then commit once. Recipes are loaded one at a time, because a
/// first crawl can bring thousands of large ones, and parsed on a blocking
/// thread. Returns the number of recipes indexed.
pub async fn reindex_recipes(
    pool: &DbPool,
    search_index: &SearchIndex,
    recipe_ids: &[i64],
) -> Result<usize> {
    if recipe_ids.is_empty() {
        return Ok(0);
    }

    let mut writer = search_index.locked_writer().await?;
    let written = async {
        for &recipe_id in recipe_ids {
            let mut recipe = db::recipes::get_recipe(pool, recipe_id).await?;
            let extras = IndexExtras::load(pool, &recipe).await?;
            let instructions = match recipe.content.take() {
                // One recipe that cannot be rendered must not keep the others
                // out of the index.
                Some(content) => run_blocking(move || instructions_text(&content))
                    .await
                    .map_err(|e| tracing::warn!("Indexing recipe {recipe_id} by title only: {e}"))
                    .ok(),
                None => None,
            };
            search_index.index_recipe_text(&mut writer, &recipe, &extras, instructions)?;
        }
        search_index.commit(&mut writer)
    }
    .await;
    if let Err(e) = written {
        // Discard this batch's pending deletes/adds explicitly so a partial
        // batch is never committed by a later writer.
        if let Err(rollback_error) = writer.rollback() {
            tracing::warn!("Failed to roll back the search index writer: {rollback_error}");
        }
        return Err(e);
    }

    Ok(recipe_ids.len())
}
