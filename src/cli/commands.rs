use crate::utils::feed_validation::validate_feed_url;
use crate::{Error, Result};
use reqwest::Client;
use serde::Deserialize;
use std::io::Write;
use std::path::Path;
use tracing::{info, warn};

/// Search for recipes
pub async fn search(
    server_url: &str,
    query: &str,
    tags: Option<String>,
    max_time: Option<i64>,
) -> Result<()> {
    let client = Client::new();

    // Build query params
    let mut url = format!("{}/api/search?q={}", server_url, urlencoding::encode(query));

    if let Some(tags) = tags {
        url.push_str(&format!("&tags={}", urlencoding::encode(&tags)));
    }

    if let Some(max_time) = max_time {
        url.push_str(&format!("&max_time={max_time}"));
    }

    // Make request
    let response = client.get(&url).send().await?;

    if !response.status().is_success() {
        return Err(Error::Http(response.error_for_status().unwrap_err()));
    }

    let search_results: SearchResponse = response.json().await?;

    // Display results
    print_search_results(&search_results);

    Ok(())
}

/// Download a recipe by ID
///
/// The file is named after the recipe's title, which its publisher chooses, so
/// an existing file is replaced only with `force`.
pub async fn download(
    server_url: &str,
    recipe_id: i64,
    output_dir: Option<String>,
    force: bool,
) -> Result<()> {
    let client = Client::new();

    // Get recipe details first
    let recipe_url = format!("{server_url}/api/recipes/{recipe_id}");
    let recipe_response = client.get(&recipe_url).send().await?;

    if !recipe_response.status().is_success() {
        return Err(Error::NotFound(format!("Recipe {recipe_id} not found")));
    }

    let recipe: RecipeDetail = recipe_response.json().await?;

    // Download the .cook file
    let download_url = format!("{server_url}/api/recipes/{recipe_id}/download");
    let download_response = client.get(&download_url).send().await?;

    if !download_response.status().is_success() {
        return Err(Error::Internal("Failed to download recipe".to_string()));
    }

    let content = download_response.text().await?;

    // Sanitize filename to prevent path traversal
    let safe_filename = sanitize_filename(&recipe.title);
    if safe_filename.is_empty() {
        return Err(Error::Validation(
            "Invalid recipe title for filename".to_string(),
        ));
    }

    // Determine and validate output path
    let output_path = if let Some(dir) = output_dir {
        let validated_dir = validate_output_dir(&dir)?;
        std::fs::create_dir_all(&validated_dir)?;
        validated_dir.join(format!("{safe_filename}.cook"))
    } else {
        std::path::PathBuf::from(format!("{safe_filename}.cook"))
    };

    // Write to file
    if force {
        std::fs::write(&output_path, content)?;
    } else {
        std::fs::File::create_new(&output_path)
            .and_then(|mut file| file.write_all(content.as_bytes()))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => Error::Validation(format!(
                    "{} already exists: use --force to replace it",
                    output_path.display()
                )),
                _ => Error::Io(e),
            })?;
    }

    println!("✓ Downloaded: {}", output_path.display());
    println!("  Title: {}", printable(&recipe.title));
    if let Some(summary) = &recipe.summary {
        if !summary.is_empty() {
            println!("  Summary: {}", printable(summary));
        }
    }

    Ok(())
}

/// Publish recipes from a directory as an Atom feed. `base_url` is the public
/// URL of the folder that will hold the feed and the `.cook` files.
pub async fn publish(
    input_dir: &str,
    output_file: &str,
    base_url: &str,
    author_name: Option<String>,
    feed_title: Option<String>,
) -> Result<()> {
    use std::fs;

    let base_url = base_url.trim_end_matches('/');
    if crate::utils::limits::web_url(base_url).is_none() || url::Url::parse(base_url).is_err() {
        return Err(Error::Validation(format!(
            "Base URL must be an http(s) URL: {base_url}"
        )));
    }

    let input_path = Path::new(input_dir);

    if !input_path.exists() || !input_path.is_dir() {
        return Err(Error::Validation(format!(
            "Directory not found: {input_dir}"
        )));
    }

    // Find all .cook files
    let mut recipes = Vec::new();

    for entry in fs::read_dir(input_path)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("cook") {
            let content = fs::read_to_string(&path)?;
            let filename = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();

            recipes.push((filename, content));
        }
    }

    if recipes.is_empty() {
        return Err(Error::Validation(
            "No .cook files found in directory".to_string(),
        ));
    }

    // Directories are listed in no particular order
    recipes.sort();

    // Generate Atom feed
    let feed_name = Path::new(output_file)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("feed.xml");
    let feed_xml = generate_atom_feed(
        &recipes,
        &author_name.unwrap_or_else(|| "Unknown".to_string()),
        &feed_title.unwrap_or_else(|| "Recipe Collection".to_string()),
        &format!("{base_url}/"),
        feed_name,
    );

    // Write feed file
    fs::write(output_file, feed_xml)?;

    println!("✓ Generated feed: {output_file}");
    println!("  Recipes: {}", recipes.len());
    println!("\nTo publish:");
    println!("  1. Upload the feed and the .cook files to {base_url}/");
    println!("  2. Add the feed URL to a federation server");

    Ok(())
}

// Helper functions

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Validate and canonicalize output directory path
fn validate_output_dir(dir: &str) -> Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(dir);

    // Check for path traversal attempts
    if dir.contains("..") {
        warn!(
            "Security: Blocked path traversal attempt in directory: {}",
            dir
        );
        return Err(Error::Validation("Path traversal not allowed".to_string()));
    }

    // Canonicalize the path to resolve any symbolic links or relative paths
    let canonical_path = if path.exists() {
        path.canonicalize()
            .map_err(|e| Error::Internal(format!("Failed to canonicalize path: {e}")))?
    } else {
        path
    };

    Ok(canonical_path)
}

fn print_search_results(results: &SearchResponse) {
    if results.results.is_empty() {
        println!("No recipes found");
        return;
    }

    println!("\nFound {} recipes:\n", results.pagination.total);
    println!("{:<5} {:<50} {:<20}", "ID", "Title", "Tags");
    println!("{}", "-".repeat(75));

    for recipe in &results.results {
        let tags = recipe.tags.join(", ");

        println!(
            "{:<5} {:<50} {:<20}",
            recipe.id,
            truncate(&printable(&recipe.title), 48),
            truncate(&printable(&tags), 18)
        );
    }

    println!(
        "\nPage {} of {}",
        results.pagination.page, results.pagination.total_pages
    );
    println!("\nTo download a recipe: federation download <ID>");
}

/// Text from a server or feed for the terminal, without the control characters
/// that move the cursor, change colours or reverse the text.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '\u{FFFD}',
            c if c.is_control() => '\u{FFFD}',
            c => c,
        })
        .collect()
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let kept: String = s.chars().take(max_len - 3).collect();
        format!("{kept}...")
    }
}

/// `base_url` ends with a slash.
fn generate_atom_feed(
    recipes: &[(String, String)],
    author: &str,
    title: &str,
    base_url: &str,
    feed_name: &str,
) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    let link = |file: &str| escape_xml(&format!("{base_url}{}", urlencoding::encode(file)));
    let feed_url = link(feed_name);

    let mut feed = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>{}</title>
  <link href="{feed_url}" rel="self"/>
  <updated>{now}</updated>
  <author>
    <name>{}</name>
  </author>
  <id>{feed_url}</id>
"#,
        escape_xml(title),
        escape_xml(author),
    );

    for (filename, content) in recipes {
        let (recipe_title, tags, summary) = parse_recipe_metadata(content, filename);
        let recipe_url = link(&format!("{filename}.cook"));

        feed.push_str(&format!(
            r#"
  <entry>
    <id>{recipe_url}</id>
    <title>{}</title>
    <link href="{recipe_url}" rel="enclosure"/>
    <updated>{now}</updated>
    <summary>{}</summary>
"#,
            escape_xml(&recipe_title),
            escape_xml(&summary)
        ));

        for tag in tags {
            feed.push_str(&format!("    <category term=\"{}\"/>\n", escape_xml(&tag)));
        }

        feed.push_str("  </entry>\n");
    }

    feed.push_str("</feed>\n");
    feed
}

/// Title, tags and summary of a recipe: what its metadata says, else a readable
/// version of the file name.
fn parse_recipe_metadata(content: &str, filename: &str) -> (String, Vec<String>, String) {
    let parsed = crate::indexer::parse_cooklang_full(content)
        .inspect_err(|e| warn!("No metadata from {}.cook: {}", filename, e))
        .ok();
    let title = crate::github::indexer::recipe_title(parsed.as_ref(), &format!("{filename}.cook"));
    let metadata = parsed.and_then(|parsed| parsed.metadata);
    let summary = metadata
        .as_ref()
        .and_then(|metadata| metadata.description.clone())
        .filter(|description| !description.trim().is_empty())
        .unwrap_or_else(|| format!("Recipe: {title}"));
    let tags = metadata.map(|metadata| metadata.tags).unwrap_or_default();

    (title, tags, summary)
}

fn escape_xml(s: &str) -> String {
    // XML has no way to write the other control characters
    s.replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Validate a feed URL
pub async fn validate_feed(url: &str) -> Result<()> {
    match validate_feed_url(url).await {
        Ok(info) => {
            println!(
                "\x1b[32m\u{2713}\x1b[0m Valid feed: \"{}\"",
                printable(&info.title)
            );
            println!("  Type: {}", info.feed_type);
            println!("  Entries: {}", info.entry_count);

            if !info.sample_entries.is_empty() {
                println!("  Sample entries:");
                for entry in &info.sample_entries {
                    println!("    - {}", printable(entry));
                }
            }

            Ok(())
        }
        Err(e) => {
            println!(
                "\x1b[31m\u{2717}\x1b[0m Invalid feed: {}",
                printable(&e.to_string())
            );
            Err(e)
        }
    }
}

/// Reindex a feed by URL - deletes all recipes and resets caching headers
///
/// Returns the number of recipes deleted.
/// Does NOT trigger a crawl - that should be done separately.
pub async fn reindex_feed(pool: &crate::db::DbPool, url: &str) -> Result<i64> {
    use crate::db::feeds;

    // Look up feed by URL
    let feed = feeds::get_feed_by_url(pool, url)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Feed not found: {url}")))?;

    // Count recipes before deletion
    let deleted_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recipes WHERE feed_id = ?")
        .bind(feed.id)
        .fetch_one(pool)
        .await?;

    // Delete all recipes for this feed
    sqlx::query("DELETE FROM recipes WHERE feed_id = ?")
        .bind(feed.id)
        .execute(pool)
        .await?;

    // Reset feed caching headers
    sqlx::query(
        r#"
        UPDATE feeds
        SET etag = NULL, last_modified = NULL, last_fetched_at = NULL, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(chrono::Utc::now())
    .bind(feed.id)
    .execute(pool)
    .await?;

    Ok(deleted_count)
}

/// What a backfill pass did.
#[derive(Debug, Default, Clone, Copy)]
pub struct BackfillStats {
    /// Recipes considered (had content, and matched the locale predicate).
    pub scanned: usize,
    /// Recipes whose locale we resolved and stored.
    pub updated: usize,
    /// Recipes we could not resolve a locale for.
    pub skipped: usize,
    /// Recipes whose empty servings, total time or difficulty were filled
    /// from their Cooklang metadata.
    pub facts_filled: usize,
    /// Recipes with no stored ingredients whose ingredient list was filled
    /// from their Cooklang content.
    pub ingredients_filled: usize,
    /// Web feed recipes without an image that were given the one they declare.
    pub images_filled: usize,
}

/// Detect and store locales for recipes that don't have one.
///
/// Recipe content is already in the database, so this makes no network calls.
/// Every recipe with content is re-indexed in Tantivy, whether or not a locale
/// could be resolved for it — a recipe must never fall out of the search index
/// just because we can't tell what language it's in. With `force`, every
/// recipe with content is recomputed.
///
/// Per batch, the search index is committed *before* the DB locale rows are
/// written. If the process dies in between, those rows are left with
/// `locale IS NULL`, so a plain (non-`--force`) rerun picks them up again and
/// re-indexes them — `index_recipe` deletes-then-adds by recipe id, so
/// re-indexing is idempotent. The failure mode is "redo some work", not "lose
/// data".
///
/// Servings, total time and difficulty that a row lacks are filled from the
/// recipe's Cooklang metadata, indexed, and written after the same commit.
/// Stored values are never overwritten. If the process dies before the write,
/// a `--force` rerun fills them again.
///
/// Likewise, a recipe with none or only some of the ingredients of its Cooklang
/// content gets the full list (indexed, then written after the commit), so the
/// ingredient filters apply to feed recipes crawled before the crawler stored
/// ingredients, and to recipes whose import was interrupted. A recipe with any
/// ingredient that is not in its content keeps its list. A GitHub recipe with
/// no stored tags gets the ones its file declares.
///
/// A web feed recipe without an image gets the one its content declares. The
/// images of GitHub recipes depend on the files of the repository, so the next
/// sync brings those up to date.
///
/// Files that never reached the database cannot be repaired from it, so `force`
/// also makes the next sync check every file of every GitHub repository.
pub async fn backfill_locales(
    pool: &crate::db::DbPool,
    search_index: &crate::indexer::search::SearchIndex,
    force: bool,
) -> Result<BackfillStats> {
    use crate::db::models::{Recipe, RecipeIngredient};
    use crate::indexer::locale::RecipeLocale;
    use crate::indexer::recipe_facts::RecipeFacts;
    use std::collections::BTreeSet;

    /// Rows per batch. Keeps memory flat on large databases.
    const BATCH_SIZE: i64 = 500;

    let mut stats = BackfillStats::default();
    let mut last_id: i64 = 0;

    loop {
        // Keyset pagination on id: rows we update drop out of the unfiltered
        // predicate, so an OFFSET would silently skip recipes.
        let sql = if force {
            "SELECT * FROM recipes WHERE content IS NOT NULL AND id > ? ORDER BY id LIMIT ?"
        } else {
            "SELECT * FROM recipes \
             WHERE content IS NOT NULL AND locale IS NULL AND id > ? ORDER BY id LIMIT ?"
        };

        let batch: Vec<Recipe> = sqlx::query_as::<_, Recipe>(sql)
            .bind(last_id)
            .bind(BATCH_SIZE)
            .fetch_all(pool)
            .await?;

        if batch.is_empty() {
            break;
        }

        let mut writer = search_index.locked_writer().await?;
        // Locale resolved per recipe in this batch, to be written to the DB only
        // after the batch's index writes are durably committed.
        let mut resolved: Vec<(i64, Option<RecipeLocale>)> = Vec::new();
        // Facts filled per recipe in this batch, written after the commit too.
        let mut filled_facts: Vec<(i64, RecipeFacts)> = Vec::new();
        // Ingredient lists filled per recipe in this batch, likewise.
        let mut filled_ingredients: Vec<(i64, Vec<RecipeIngredient>)> = Vec::new();
        // Images filled per recipe in this batch, likewise.
        let mut filled_images: Vec<(i64, String)> = Vec::new();

        for mut recipe in batch {
            last_id = recipe.id;
            stats.scanned += 1;

            let Some(content) = recipe.content.clone() else {
                stats.skipped += 1;
                continue;
            };

            let parsed = match crate::indexer::parse_cooklang_full(&content) {
                Ok(parsed) => Some(parsed),
                Err(e) => {
                    warn!("Recipe {}: failed to parse content: {}", recipe.id, e);
                    None
                }
            };
            let locale = parsed.as_ref().and_then(crate::indexer::resolve_locale);

            if locale.is_none() {
                stats.skipped += 1;
            }

            // Apply the resolved locale (if any) to the in-memory recipe so the
            // index reflects it, then index unconditionally: a recipe with
            // content is always searchable, resolved locale or not.
            if let Some(locale) = &locale {
                recipe.locale = Some(locale.code.clone());
                recipe.locale_source = Some(locale.source.as_str().to_string());
            }

            // Servings, total time and difficulty the row lacks come from the
            // recipe's Cooklang metadata (GitHub recipes indexed before this
            // release have none). Values already stored win.
            if let Some(parsed) = &parsed {
                let stored = RecipeFacts::from_recipe(&recipe);
                let filled = stored.clone().or(parsed.facts.clone());
                if filled != stored {
                    recipe.servings = filled.servings;
                    recipe.total_time_minutes = filled.total_time_minutes;
                    recipe.difficulty = filled.difficulty.clone();
                    filled_facts.push((recipe.id, filled));
                }
            }

            let mut extras = crate::indexer::extras::IndexExtras::load(pool, &recipe).await?;

            // The tags of a GitHub recipe come from its file only, so having
            // none stored means that its import was interrupted.
            let tags = parsed
                .as_ref()
                .and_then(|parsed| parsed.metadata.as_ref())
                .map_or(&[][..], |metadata| &metadata.tags);
            if extras.file_path.is_some() && extras.tags.is_empty() && !tags.is_empty() {
                crate::db::tags::set_recipe_tags(pool, recipe.id, tags).await?;
                extras.tags = crate::db::tags::get_tags_for_recipe(pool, recipe.id).await?;
            }

            // Ingredients the row lacks come from the same parse, so the
            // ingredient filters apply to it. A stored list that is not just
            // a part of the parsed one is left alone.
            if let Some(parsed) = &parsed {
                let rows = parsed.ingredient_rows();
                let listed: BTreeSet<String> = crate::db::ingredients::storable_ingredients(&rows)
                    .map(|(name, _)| name)
                    .collect();
                let stored: BTreeSet<String> = extras.ingredients.iter().cloned().collect();
                if stored.len() < listed.len() && stored.is_subset(&listed) {
                    extras.ingredients = listed.into_iter().collect();
                    filled_ingredients.push((recipe.id, rows));
                }
            }

            if let (None, None, Some(parsed)) = (&recipe.image_url, &extras.file_path, &parsed) {
                if let Some(image) = crate::utils::metadata_image_url(parsed, &recipe.enclosure_url)
                {
                    recipe.image_url = Some(image.clone());
                    filled_images.push((recipe.id, image));
                }
            }

            search_index.index_recipe_full(&mut writer, &recipe, &extras)?;

            resolved.push((recipe.id, locale));
        }

        // Commit the index for this batch before touching the DB (Finding 2):
        // see the doc comment above for why the ordering matters.
        search_index.commit(&mut writer)?;

        for (recipe_id, facts) in filled_facts {
            crate::db::recipes::update_recipe_facts(
                pool,
                recipe_id,
                facts.servings,
                facts.total_time_minutes,
                facts.difficulty.as_deref(),
            )
            .await?;
            stats.facts_filled += 1;
        }

        for (recipe_id, rows) in filled_ingredients {
            crate::db::ingredients::set_recipe_ingredients(pool, recipe_id, &rows).await?;
            stats.ingredients_filled += 1;
        }

        for (recipe_id, image) in filled_images {
            crate::db::recipes::set_image_url(pool, recipe_id, Some(&image)).await?;
            stats.images_filled += 1;
        }

        for (recipe_id, locale) in resolved {
            let Some(locale) = locale else {
                continue;
            };

            crate::db::recipes::update_recipe_locale(
                pool,
                recipe_id,
                Some(&locale.code),
                Some(locale.source.as_str()),
            )
            .await?;

            stats.updated += 1;
        }
    }

    if force {
        crate::db::github::forget_github_feed_commits(pool).await?;
    }

    Ok(stats)
}

// Response types (matching API models)

#[derive(Debug, Deserialize)]
struct SearchResponse {
    results: Vec<RecipeCard>,
    pagination: Pagination,
}

#[derive(Debug, Deserialize)]
struct RecipeCard {
    id: i64,
    title: String,
    #[serde(rename = "summary")]
    _summary: Option<String>,
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RecipeDetail {
    #[serde(rename = "id")]
    _id: i64,
    title: String,
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Pagination {
    page: usize,
    #[serde(rename = "limit")]
    _limit: usize,
    total: usize,
    total_pages: usize,
}

/// What a cleanup pass did.
#[derive(Debug, Default, Clone, Copy)]
pub struct CleanupStats {
    /// GitHub recipes whose title was rewritten from their content or file name.
    pub retitled: usize,
    /// Recipes deleted because an older recipe had identical content.
    pub duplicates_removed: usize,
}

/// Repair recipes indexed by earlier versions of the GitHub indexer.
///
/// 1. Every GitHub recipe gets the title the current indexer would give it: the
///    declared `title:` metadata, else a humanized file name. Feed recipes keep
///    the title their feed supplied.
/// 2. Recipes sharing a content hash are collapsed onto the oldest one; the rest
///    are deleted from the database and the search index. Titles are fixed first
///    so that copies of one file that only differed by path collapse too.
///
/// Safe to rerun: a second pass finds nothing to do.
pub async fn cleanup_recipes(
    pool: &crate::db::DbPool,
    search_index: &crate::indexer::search::SearchIndex,
) -> Result<CleanupStats> {
    use crate::db::models::{GitHubRecipe, Recipe};
    use crate::github::indexer::recipe_title;

    let mut stats = CleanupStats::default();
    let mut writer = search_index.locked_writer().await?;

    let github_recipes: Vec<GitHubRecipe> =
        sqlx::query_as("SELECT * FROM github_recipes ORDER BY id")
            .fetch_all(pool)
            .await?;

    for github_recipe in github_recipes {
        let recipe: Option<Recipe> = sqlx::query_as("SELECT * FROM recipes WHERE id = ?")
            .bind(github_recipe.recipe_id)
            .fetch_optional(pool)
            .await?;
        let Some(recipe) = recipe else { continue };
        let Some(content) = recipe.content.as_deref() else {
            continue;
        };

        let parsed = crate::indexer::parse_cooklang_full(content).ok();
        let title = recipe_title(parsed.as_ref(), &github_recipe.file_path);
        if title == recipe.title {
            continue;
        }

        info!(
            "Recipe {}: retitling {:?} -> {:?}",
            recipe.id, recipe.title, title
        );
        let content_hash = crate::db::recipes::calculate_content_hash(&title, Some(content));
        sqlx::query("UPDATE recipes SET title = ?, content_hash = ?, updated_at = ? WHERE id = ?")
            .bind(&title)
            .bind(&content_hash)
            .bind(chrono::Utc::now())
            .bind(recipe.id)
            .execute(pool)
            .await?;

        let recipe = crate::db::recipes::get_recipe(pool, recipe.id).await?;
        let extras = crate::indexer::extras::IndexExtras::load(pool, &recipe).await?;
        search_index.index_recipe_full(&mut writer, &recipe, &extras)?;
        stats.retitled += 1;
    }

    let duplicated_hashes: Vec<String> = sqlx::query_scalar(
        "SELECT content_hash FROM recipes WHERE content_hash IS NOT NULL \
         GROUP BY content_hash HAVING COUNT(*) > 1",
    )
    .fetch_all(pool)
    .await?;

    for hash in duplicated_hashes {
        let mut copies = crate::db::recipes::find_duplicate_recipes(pool, &hash).await?;
        copies.sort_by_key(|r| (r.created_at, r.id));
        let keep = copies.remove(0);
        for copy in copies {
            info!(
                "Recipe {} ({:?}) duplicates recipe {}: deleting",
                copy.id, copy.title, keep.id
            );
            search_index.delete_recipe(&mut writer, copy.id)?;
            crate::db::recipes::delete_recipe(pool, copy.id).await?;
            stats.duplicates_removed += 1;
        }
    }

    search_index.commit(&mut writer)?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_text_has_no_control_characters() {
        assert_eq!(
            printable("Käse\u{1b}[31m\nred\u{202e}"),
            "Käse\u{FFFD}[31m red\u{FFFD}"
        );
    }

    #[tokio::test]
    async fn a_download_does_not_replace_a_file_unless_forced() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/api/recipes/1")
            .with_body(r#"{"id": 1, "title": "Soup", "summary": null}"#)
            .create_async()
            .await;
        server
            .mock("GET", "/api/recipes/1/download")
            .with_body("Boil @water{}.")
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let output = || Some(dir.path().to_str().unwrap().to_string());
        let file = dir.path().join("Soup.cook");
        let read = || std::fs::read_to_string(&file).unwrap();

        download(&server.url(), 1, output(), false).await.unwrap();
        assert_eq!(read(), "Boil @water{}.");

        std::fs::write(&file, "my own").unwrap();
        let error = download(&server.url(), 1, output(), false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--force"), "{error}");
        assert_eq!(read(), "my own");

        download(&server.url(), 1, output(), true).await.unwrap();
        assert_eq!(read(), "Boil @water{}.");
    }

    #[tokio::test]
    async fn a_published_feed_is_valid_and_has_public_links_only() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().to_str().unwrap();
        std::fs::write(
            dir.path().join("a & b <x>.cook"),
            "---\ntitle: Nice Soup\ntags: [soup, easy]\ndescription: Warm & good\n---\nBoil @water{}.\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("plain-rice.cook"), "Boil @rice{}.\n").unwrap();
        let output = dir.path().join("my feed.xml");

        publish(
            input,
            output.to_str().unwrap(),
            "https://example.com/recipes/",
            None,
            None,
        )
        .await
        .unwrap();

        let xml = std::fs::read_to_string(&output).unwrap();
        assert!(!xml.contains(input), "{xml}");
        assert!(xml.contains("https://example.com/recipes/my%20feed.xml"));
        let feed = crate::crawler::parser::parse_feed(&xml).unwrap();
        assert_eq!(feed.entries.len(), 2);
        let soup = &feed.entries[0];
        assert_eq!(soup.title, "Nice Soup");
        assert_eq!(soup.tags, vec!["soup", "easy"]);
        assert_eq!(soup.summary.as_deref(), Some("Warm & good"));
        assert_eq!(
            soup.enclosure_url.as_deref(),
            Some("https://example.com/recipes/a%20%26%20b%20%3Cx%3E.cook")
        );
        assert_eq!(feed.entries[1].title, "Plain Rice");

        let error = publish(input, "unused.xml", input, None, None).await;
        assert!(error.is_err(), "a folder is no base URL");
    }
}
