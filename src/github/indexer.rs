use crate::github::{client::GitHubClient, config::GitHubConfig, models::TreeEntry};
use crate::indexer::recipe_facts::RecipeFacts;
use crate::utils::{resolve_image_url, run_blocking};
use crate::{
    db::{
        self,
        models::{NewFeed, NewGitHubFeed, NewGitHubRecipe, NewRecipe, UpdateRecipe},
        DbPool,
    },
    indexer::search::SearchIndex,
    Error, Result,
};
use futures::stream::{self, StreamExt};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info, warn};

/// GitHub repository indexer
#[derive(Clone)]
pub struct GitHubIndexer {
    client: GitHubClient,
    pool: DbPool,
    search_index: Arc<SearchIndex>,
    config: GitHubConfig,
    /// Serialises the "is this content already known?" check with the insert
    /// that follows it. Files are processed concurrently, and without this two
    /// copies of one recipe both pass the check before either row exists.
    create_lock: Arc<tokio::sync::Mutex<()>>,
}

impl GitHubIndexer {
    /// Create a new GitHub indexer
    pub fn new(config: GitHubConfig, pool: DbPool, search_index: Arc<SearchIndex>) -> Result<Self> {
        let client = GitHubClient::new(config.clone())?;

        Ok(Self {
            client,
            pool,
            search_index,
            config,
            create_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Add a GitHub repository to the federation
    pub async fn add_repository(&self, repository_url: &str) -> Result<i64> {
        info!("Adding GitHub repository: {}", repository_url);

        // Parse repository URL
        let repo_info = crate::github::parse_repository_url(repository_url)?;

        // Check if repository already exists
        if let Some(existing) =
            db::github::get_github_feed_by_repo(&self.pool, &repo_info.owner, &repo_info.repo)
                .await?
        {
            return Err(Error::Validation(format!(
                "Repository {}/{} is already indexed (ID: {})",
                repo_info.owner, repo_info.repo, existing.id
            )));
        }

        // Fetch repository information from GitHub
        let github_repo = self
            .client
            .get_repository(&repo_info.owner, &repo_info.repo)
            .await?;

        // Check if repository is archived
        if github_repo.archived {
            return Err(Error::Validation(format!(
                "Repository {}/{} is archived and cannot be indexed",
                repo_info.owner, repo_info.repo
            )));
        }

        // Create feed for this repository
        let new_feed = NewFeed {
            url: repository_url.to_string(),
            title: Some(
                github_repo
                    .description
                    .unwrap_or(github_repo.full_name.clone()),
            ),
        };

        let feed = db::feeds::create_feed(&self.pool, &new_feed).await?;

        // Create GitHub feed entry
        let new_github_feed = NewGitHubFeed {
            feed_id: feed.id,
            repository_url: repository_url.to_string(),
            owner: repo_info.owner,
            repo_name: repo_info.repo,
            default_branch: github_repo.default_branch,
        };

        let github_feed = db::github::create_github_feed(&self.pool, &new_github_feed).await?;

        // Index the repository
        self.index_repository(github_feed.id).await?;

        Ok(github_feed.id)
    }

    /// Index or re-index a GitHub repository
    pub async fn index_repository(&self, github_feed_id: i64) -> Result<usize> {
        info!("Indexing GitHub repository: {}", github_feed_id);

        // Get GitHub feed info
        let mut github_feed = db::github::get_github_feed(&self.pool, github_feed_id).await?;

        // Fetch current repository info to ensure we have the latest default branch
        let github_repo = self
            .client
            .get_repository(&github_feed.owner, &github_feed.repo_name)
            .await?;

        // Update default branch if it has changed
        if github_repo.default_branch != github_feed.default_branch {
            info!(
                "Default branch changed for {}/{}: {} -> {}",
                github_feed.owner,
                github_feed.repo_name,
                github_feed.default_branch,
                github_repo.default_branch
            );
            github_feed = db::github::update_github_feed_branch(
                &self.pool,
                github_feed_id,
                &github_repo.default_branch,
            )
            .await?;
        }

        // Get latest commit SHA
        let latest_commit_sha = self
            .client
            .get_branch_commit(
                &github_feed.owner,
                &github_feed.repo_name,
                &github_feed.default_branch,
            )
            .await?;

        // Check if repository has changed
        if let Some(last_sha) = &github_feed.last_commit_sha {
            if last_sha == &latest_commit_sha {
                debug!("Repository hasn't changed, skipping indexing");
                return Ok(0);
            }
        }

        // Get commit to find tree SHA
        let commit = self
            .client
            .get_commit(
                &github_feed.owner,
                &github_feed.repo_name,
                &latest_commit_sha,
            )
            .await?;

        // Get repository tree
        let tree = self
            .client
            .get_tree(
                &github_feed.owner,
                &github_feed.repo_name,
                &commit.commit.tree.sha,
            )
            .await?;

        // Every .cook file, for finding out below which recipes are gone
        let cook_paths: HashSet<String> = tree
            .tree
            .iter()
            .filter(|entry| is_cook_file(entry))
            .map(|entry| entry.path.clone())
            .collect();
        let files = Arc::new(RepoFiles {
            paths: tree
                .tree
                .iter()
                .filter(|entry| entry.entry_type == "blob")
                .map(|entry| entry.path.clone())
                .collect(),
            complete: !tree.truncated,
        });

        // The files to index, as owned data
        let cook_files = self.files_to_index(&tree.tree);
        if cook_files.len() < cook_paths.len() {
            warn!(
                "Leaving out {} of {} .cook files in {}/{}: too large or too many",
                cook_paths.len() - cook_files.len(),
                cook_paths.len(),
                github_feed.owner,
                github_feed.repo_name
            );
        }

        // A cut-off listing does not tell which files are gone
        if !tree.truncated {
            self.follow_moved_files(&github_feed, &cook_files, &cook_paths)
                .await?;
        }

        let total_recipes = cook_files.len();
        info!(
            "Found {} .cook files in {}/{} - Processing with concurrency {}",
            total_recipes, github_feed.owner, github_feed.repo_name, self.config.recipe_concurrency
        );

        // Start timing
        let start = Instant::now();

        // Process recipes in parallel
        let concurrency = self.config.recipe_concurrency;
        let results: Vec<_> = stream::iter(cook_files)
            .map(|(path, sha)| {
                let indexer = self.clone();
                let github_feed = github_feed.clone();
                let files = Arc::clone(&files);
                async move {
                    indexer
                        .index_recipe(&github_feed, &path, &sha, &files)
                        .await
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;

        // Count successes and collect successful recipe IDs for batch search indexing
        let mut indexed_count = 0;
        let mut failed_count = 0;
        let mut successful_recipe_ids = Vec::new();

        for result in results {
            match result {
                Ok(Some(recipe_id)) => {
                    indexed_count += 1;
                    successful_recipe_ids.push(recipe_id);
                }
                Ok(None) => {}
                Err(e) => {
                    failed_count += 1;
                    warn!("Failed to index recipe: {}", e);
                }
            }
        }

        // Files that left the repository take their recipes with them. A cut-off
        // listing does not tell which ones did.
        let stale: Vec<_> = if tree.truncated {
            warn!(
                "GitHub cut off the file list of {}/{}: recipes of removed files are kept",
                github_feed.owner, github_feed.repo_name
            );
            Vec::new()
        } else {
            db::github::list_github_recipes_by_feed(&self.pool, github_feed_id)
                .await?
                .into_iter()
                .filter(|r| !cook_paths.contains(&r.file_path))
                .collect()
        };

        // Files that left the repository leave the index and the database.
        if !stale.is_empty() {
            let mut search_writer = self.search_index.locked_writer().await?;

            for github_recipe in &stale {
                info!(
                    "Removing {}/{}:{}: no longer in the repository",
                    github_feed.owner, github_feed.repo_name, github_recipe.file_path
                );
                self.search_index
                    .delete_recipe(&mut search_writer, github_recipe.recipe_id)?;
                db::recipes::delete_recipe(&self.pool, github_recipe.recipe_id).await?;
            }

            self.search_index.commit(&mut search_writer)?;
        }

        // Every recipe still in the repository is (re)indexed with its tags,
        // ingredients, file path and feed title, with a single commit.
        crate::indexer::extras::reindex_recipes(
            &self.pool,
            &self.search_index,
            &successful_recipe_ids,
        )
        .await?;

        // Remember the commit only when all of it is imported: a repository at
        // its remembered commit is skipped, so a failed file would stay missing
        // until the next push.
        if failed_count == 0 {
            db::github::update_github_feed_commit(&self.pool, github_feed_id, &latest_commit_sha)
                .await?;
        } else {
            warn!(
                "{} files of {}/{} failed and are retried on the next sync",
                failed_count, github_feed.owner, github_feed.repo_name
            );
        }

        // Calculate metrics
        let duration = start.elapsed();
        let recipes_per_second = if duration.as_secs_f64() > 0.0 {
            indexed_count as f64 / duration.as_secs_f64()
        } else {
            0.0
        };

        info!(
            "Indexed repository {}/{} - {}/{} recipes in {:.2}s ({:.1} recipes/sec)",
            github_feed.owner,
            github_feed.repo_name,
            indexed_count,
            total_recipes,
            duration.as_secs_f64(),
            recipes_per_second
        );

        Ok(indexed_count)
    }

    /// Let the recipes of moved or renamed files follow them, so they keep their
    /// id and address. A file has moved when its old path is gone and a path
    /// without a recipe has the same content.
    async fn follow_moved_files(
        &self,
        github_feed: &crate::db::models::GitHubFeed,
        cook_files: &[(String, String)],
        cook_paths: &HashSet<String>,
    ) -> Result<()> {
        let (known, gone): (Vec<_>, Vec<_>) =
            db::github::list_github_recipes_by_feed(&self.pool, github_feed.id)
                .await?
                .into_iter()
                .partition(|r| cook_paths.contains(&r.file_path));
        let known: HashSet<&str> = known.iter().map(|r| r.file_path.as_str()).collect();
        let mut new_paths: HashMap<&str, Vec<&str>> = HashMap::new();
        for (path, sha) in cook_files {
            if !known.contains(path.as_str()) {
                new_paths.entry(sha).or_default().push(path);
            }
        }

        for github_recipe in &gone {
            let Some(path) = new_paths
                .get_mut(github_recipe.file_sha.as_str())
                .and_then(Vec::pop)
            else {
                continue;
            };
            info!(
                "{}/{}: {} moved to {}",
                github_feed.owner, github_feed.repo_name, github_recipe.file_path, path
            );
            let moved = self.new_github_recipe(github_feed, github_recipe.recipe_id, path);
            // Not moved, the file is imported as a new recipe.
            if let Err(e) = db::github::move_github_recipe(&self.pool, github_recipe, &moved).await
            {
                warn!("Failed to move recipe {}: {}", github_recipe.recipe_id, e);
            }
        }

        Ok(())
    }

    /// The row that ties a recipe to its file. It gets the file's SHA only when
    /// everything is stored, so an interrupted import is redone.
    fn new_github_recipe(
        &self,
        github_feed: &crate::db::models::GitHubFeed,
        recipe_id: i64,
        file_path: &str,
    ) -> NewGitHubRecipe {
        NewGitHubRecipe {
            recipe_id,
            github_feed_id: github_feed.id,
            file_path: file_path.to_string(),
            file_sha: IMPORT_UNFINISHED.to_string(),
            raw_url: self.config.raw_url(
                &github_feed.owner,
                &github_feed.repo_name,
                &github_feed.default_branch,
                file_path,
            ),
            html_url: html_url(github_feed, file_path),
        }
    }

    /// Index a single recipe file from GitHub
    /// Returns the recipe ID on success
    async fn index_recipe(
        &self,
        github_feed: &crate::db::models::GitHubFeed,
        file_path: &str,
        file_sha: &str,
        files: &RepoFiles,
    ) -> Result<Option<i64>> {
        debug!("Indexing recipe: {}", file_path);

        // Check if recipe already exists with same SHA
        let existing =
            db::github::get_github_recipe_by_path(&self.pool, github_feed.id, file_path).await?;
        if let Some(existing) = &existing {
            if existing.file_sha == file_sha {
                debug!("Recipe {} hasn't changed, skipping", file_path);
                if files.complete {
                    self.refresh_image(github_feed, existing.recipe_id, file_path, files)
                        .await?;
                }
                return Ok(Some(existing.recipe_id));
            }
        }

        // Download raw content
        let raw_url = self.config.raw_url(
            &github_feed.owner,
            &github_feed.repo_name,
            &github_feed.default_branch,
            file_path,
        );

        let content = self.client.download_raw_content(&raw_url).await?;

        // Parse Cooklang content to extract metadata
        let path = file_path.to_string();
        let (content, parsed, title, content_hash) = run_blocking(move || {
            let parsed = crate::indexer::parse_cooklang_full(&content);
            let title = recipe_title(parsed.as_ref().ok(), &path);
            // Content hash identifies the same recipe wherever it lives: a
            // second path in this repository, a fork, or a mirror feed.
            let content_hash = db::recipes::calculate_content_hash(&title, Some(&content));
            (content, parsed, title, content_hash)
        })
        .await?;

        // The file is the only source of a GitHub recipe's servings, total
        // time and difficulty: a key removed from a file that parses clears the
        // column. A file that does not parse tells us nothing, so an update
        // keeps the stored values (`None` here).
        let parsed_facts = parsed
            .as_ref()
            .ok()
            .map(|parsed_data| parsed_data.facts.clone());
        // Locale: declared `locale:` metadata wins, otherwise detected from text.
        let locale = parsed
            .as_ref()
            .ok()
            .and_then(crate::indexer::resolve_locale);
        let (locale_code, locale_source) = match &locale {
            Some(l) => (Some(l.code.clone()), Some(l.source.as_str().to_string())),
            None => (None, None),
        };

        let image_url = self.recipe_image(github_feed, parsed.as_ref().ok(), file_path, files);

        let html_url = html_url(github_feed, file_path);
        let github_recipe = |recipe_id| self.new_github_recipe(github_feed, recipe_id, file_path);

        // An import may also have stopped before that row was stored.
        let existing = match existing {
            Some(existing) => Some(existing),
            None => match db::recipes::find_by_feed_and_external_id(
                &self.pool,
                github_feed.feed_id,
                file_path,
            )
            .await?
            {
                Some(recipe) => Some(
                    db::github::create_github_recipe(&self.pool, &github_recipe(recipe.id)).await?,
                ),
                None => None,
            },
        };

        // Create or update recipe
        let (recipe_id, github_recipe_id) = if let Some(existing) = existing {
            // The file changed upstream: refresh everything we derive from it.
            let recipe = db::recipes::get_recipe(&self.pool, existing.recipe_id).await?;
            let facts = parsed_facts
                .clone()
                .unwrap_or_else(|| RecipeFacts::from_recipe(&recipe));
            let update = UpdateRecipe {
                title: Some(title.clone()),
                source_url: Some(html_url.clone()),
                content: Some(content.clone()),
                summary: None,
                servings: facts.servings,
                total_time_minutes: facts.total_time_minutes,
                // Cooklang has no standard active-time key; keep what we have.
                active_time_minutes: recipe.active_time_minutes,
                difficulty: facts.difficulty.clone(),
                image_url,
                updated_at: None,
            };
            db::recipes::update_recipe(&self.pool, recipe.id, &update).await?;
            db::recipes::set_content_hash(&self.pool, recipe.id, &content_hash).await?;
            db::recipes::update_recipe_locale(
                &self.pool,
                recipe.id,
                locale_code.as_deref(),
                locale_source.as_deref(),
            )
            .await?;

            (recipe.id, existing.id)
        } else {
            let _guard = self.create_lock.lock().await;

            if let Some(duplicate) =
                db::recipes::find_recipe_by_content_hash(&self.pool, &content_hash).await?
            {
                info!(
                    "Skipping {}/{}:{}: identical to recipe {} ({})",
                    github_feed.owner,
                    github_feed.repo_name,
                    file_path,
                    duplicate.id,
                    duplicate.title
                );
                return Ok(None);
            }

            let content_hash = Some(content_hash);

            let facts = parsed_facts.unwrap_or_default();
            let new_recipe = NewRecipe {
                feed_id: github_feed.feed_id,
                external_id: file_path.to_string(),
                title: title.clone(),
                source_url: Some(html_url.clone()),
                enclosure_url: raw_url.clone(),
                content: Some(content.clone()),
                summary: None,
                servings: facts.servings,
                total_time_minutes: facts.total_time_minutes,
                active_time_minutes: None,
                difficulty: facts.difficulty,
                image_url,
                published_at: None,
                content_hash,
                content_etag: None,
                content_last_modified: None,
                feed_entry_updated: None,
                locale: locale_code.clone(),
                locale_source: locale_source.clone(),
            };

            let recipe = db::recipes::create_recipe(&self.pool, &new_recipe).await?;

            let created =
                db::github::create_github_recipe(&self.pool, &github_recipe(recipe.id)).await?;

            (recipe.id, created.id)
        };

        // Extract and store ingredients, cookware, and tags from parsed content
        if let Ok(parsed_data) = parsed {
            db::ingredients::store_parsed_ingredients(&self.pool, recipe_id, &parsed_data).await?;

            // Store metadata tags from recipe
            if let Some(metadata) = &parsed_data.metadata {
                if !metadata.tags.is_empty() {
                    db::tags::set_recipe_tags(&self.pool, recipe_id, &metadata.tags).await?;
                }
            }
        }

        db::github::update_github_recipe_sha(&self.pool, github_recipe_id, file_sha).await?;

        // Return recipe ID for batch search indexing
        Ok(Some(recipe_id))
    }

    /// Remove a GitHub repository from the federation
    pub async fn remove_repository(&self, github_feed_id: i64) -> Result<()> {
        info!("Removing GitHub repository: {}", github_feed_id);

        // Get GitHub feed
        let github_feed = db::github::get_github_feed(&self.pool, github_feed_id).await?;

        // Get all recipes for this feed
        let recipes = db::github::list_github_recipes_by_feed(&self.pool, github_feed_id).await?;

        // Remove from search index
        let mut writer = self.search_index.locked_writer().await?;
        for recipe in &recipes {
            if let Err(e) = self
                .search_index
                .delete_recipe(&mut writer, recipe.recipe_id)
            {
                warn!(
                    "Failed to remove recipe {} from search index: {}",
                    recipe.recipe_id, e
                );
            }
        }
        self.search_index.commit(&mut writer)?;

        // Delete GitHub feed (cascades to recipes)
        db::github::delete_github_feed(&self.pool, github_feed_id).await?;

        // Delete the base feed
        db::feeds::delete_feed(&self.pool, github_feed.feed_id).await?;

        info!("Successfully removed GitHub repository: {}", github_feed_id);

        Ok(())
    }

    /// List the GitHub repositories to sync, without the disabled ones
    pub async fn list_repositories(&self) -> Result<Vec<crate::db::models::GitHubFeedWithStats>> {
        db::github::list_github_feeds_with_stats(&self.pool).await
    }

    /// Get rate limit status
    pub async fn get_rate_limit_status(&self) -> (u32, u32, chrono::DateTime<chrono::Utc>) {
        self.client.get_rate_limit_status().await
    }

    /// The path and SHA of the `.cook` files to index: none larger than the
    /// file size limit, and only as many as fit the limits per repository.
    /// Sizes come from the listing, before anything is downloaded.
    fn files_to_index(&self, tree: &[TreeEntry]) -> Vec<(String, String)> {
        let mut bytes = 0;
        tree.iter()
            .filter(|entry| is_cook_file(entry))
            .filter(|entry| entry.size.unwrap_or(0) <= self.config.max_file_size_bytes)
            .take(self.config.max_files_per_repo)
            .take_while(|entry| {
                bytes += entry.size.unwrap_or(0);
                bytes <= self.config.max_bytes_per_repo
            })
            .map(|entry| (entry.path.clone(), entry.sha.clone()))
            .collect()
    }

    /// The image of a recipe: the one it declares, else the image file next to it
    /// with the same name.
    fn recipe_image(
        &self,
        github_feed: &crate::db::models::GitHubFeed,
        parsed: Option<&crate::indexer::ParsedRecipeData>,
        file_path: &str,
        files: &RepoFiles,
    ) -> Option<String> {
        let raw_url = |path: &str| {
            self.config.raw_url(
                &github_feed.owner,
                &github_feed.repo_name,
                &github_feed.default_branch,
                path,
            )
        };
        let declared = parsed
            .and_then(|parsed| parsed.metadata.as_ref())
            .and_then(|metadata| metadata.image.as_deref())
            .and_then(|image| {
                if url::Url::parse(image).is_ok() {
                    return resolve_image_url(image, &raw_url(file_path));
                }
                match files.find_declared(file_path, image) {
                    Some(path) => Some(raw_url(&path)),
                    // The file may be in the part of the list that is cut off.
                    None if !files.complete => resolve_image_url(image, &raw_url(file_path)),
                    None => None,
                }
            });
        declared.or_else(|| files.find_sibling(file_path).map(|path| raw_url(&path)))
    }

    /// Bring the image of a recipe up to date whose own file has not changed:
    /// image files come and go without it.
    async fn refresh_image(
        &self,
        github_feed: &crate::db::models::GitHubFeed,
        recipe_id: i64,
        file_path: &str,
        files: &RepoFiles,
    ) -> Result<()> {
        let recipe = db::recipes::get_recipe(&self.pool, recipe_id).await?;
        let Some(content) = recipe.content else {
            return Ok(());
        };
        let parsed = run_blocking(move || {
            crate::indexer::cooklang_parser::parse_recipe_for_view(&content).ok()
        })
        .await?;
        // Without its metadata, a stored image cannot be told to be outdated.
        if parsed.is_none() {
            return Ok(());
        }

        let image_url = self.recipe_image(github_feed, parsed.as_ref(), file_path, files);
        if image_url != recipe.image_url {
            db::recipes::set_image_url(&self.pool, recipe_id, image_url.as_deref()).await?;
        }
        Ok(())
    }
}

/// The files of a repository
struct RepoFiles {
    paths: HashSet<String>,
    /// Whether GitHub listed all of them
    complete: bool,
}

impl RepoFiles {
    /// The file a recipe names as its image: relative to the recipe, or to the
    /// top of the repository.
    fn find_declared(&self, recipe_path: &str, image: &str) -> Option<String> {
        let folder = recipe_path
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder);
        // The name may be written as in a URL, with `%20` for a space.
        let decoded = urlencoding::decode(image).unwrap_or(Cow::Borrowed(image));
        let mut candidates = [image, &decoded]
            .into_iter()
            .flat_map(|image| [folder, ""].map(|base| join_path(base, image)))
            .flatten();
        candidates.find(|path| self.paths.contains(path))
    }

    /// The image file next to a recipe with the same name.
    fn find_sibling(&self, recipe_path: &str) -> Option<String> {
        let recipe_base = recipe_path.strip_suffix(".cook")?;
        IMAGE_EXTENSIONS
            .iter()
            .map(|ext| format!("{recipe_base}{ext}"))
            .find(|path| self.paths.contains(path))
    }
}

/// `path` starting from the folder `base`, without `.` and `..`. `None` when it
/// leaves the repository.
fn join_path(base: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The page of a file on GitHub
fn html_url(github_feed: &crate::db::models::GitHubFeed, file_path: &str) -> String {
    format!(
        "https://github.com/{}/{}/blob/{}/{}",
        github_feed.owner, github_feed.repo_name, github_feed.default_branch, file_path
    )
}

/// The stored SHA of a file whose import has not finished. No file has it.
const IMPORT_UNFINISHED: &str = "";

/// Extensions of the image files looked for next to a recipe
const IMAGE_EXTENSIONS: [&str; 5] = [".jpg", ".jpeg", ".png", ".webp", ".gif"];

fn is_cook_file(entry: &TreeEntry) -> bool {
    entry.entry_type == "blob" && entry.path.ends_with(".cook")
}

/// The title of a GitHub recipe: a declared `title:` wins; otherwise something
/// readable is made out of the file name.
pub fn recipe_title(parsed: Option<&crate::indexer::ParsedRecipeData>, file_path: &str) -> String {
    parsed
        .and_then(|p| p.metadata.as_ref())
        .and_then(|m| m.title.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| title_from_path(file_path))
}

/// A readable title from a recipe's path: the file stem with any leading
/// `YYYY-MM-DD-` date dropped, separators turned into spaces and each word
/// capitalised. `recipes/2025-12-01-tiramisu-brownies.cook` becomes
/// `Tiramisu Brownies`.
pub fn title_from_path(file_path: &str) -> String {
    let stem = file_path
        .rsplit('/')
        .next()
        .unwrap_or(file_path)
        .strip_suffix(".cook")
        .unwrap_or(file_path);

    let stem = strip_leading_date(stem);

    // A name with spaces was written for people already; its hyphens are
    // deliberate ("Sweet-and-Spicy Ketchup").
    if stem.contains(char::is_whitespace) {
        return stem.trim().to_string();
    }

    let words: Vec<String> = stem
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(capitalize)
        .collect();

    if words.is_empty() {
        stem.to_string()
    } else {
        words.join(" ")
    }
}

fn strip_leading_date(stem: &str) -> &str {
    let bytes = stem.as_bytes();
    let is_date = bytes.len() > 11
        && bytes[..10].iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
        && bytes[10] == b'-';
    if is_date {
        &stem[11..]
    } else {
        stem
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) if word.chars().any(char::is_lowercase) || word.chars().count() == 1 => {
            first.to_uppercase().collect::<String>() + chars.as_str()
        }
        // Leave acronyms and mixed-case words like "BBQ" or "McMuffin" alone.
        Some(_) => word.to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod title_tests {
    use super::title_from_path;

    #[test]
    fn humanizes_dated_slugs() {
        assert_eq!(
            title_from_path("recipes/2025-12-01-tiramisu-brownies.cook"),
            "Tiramisu Brownies"
        );
        assert_eq!(
            title_from_path("2025-12-04-cottage_cheese-gnocchi.cook"),
            "Cottage Cheese Gnocchi"
        );
    }

    #[test]
    fn keeps_already_readable_names() {
        assert_eq!(
            title_from_path("cook/sides/Vegan Caesar Salad.cook"),
            "Vegan Caesar Salad"
        );
        assert_eq!(title_from_path("BBQ Ribs.cook"), "BBQ Ribs");
        assert_eq!(title_from_path("Pizza.cook"), "Pizza");
    }

    #[test]
    fn keeps_hyphens_in_names_that_already_have_spaces() {
        assert_eq!(
            title_from_path("Sweet-and-Spicy Ketchup.cook"),
            "Sweet-and-Spicy Ketchup"
        );
        assert_eq!(
            title_from_path("Gnudi with Tomato-Butter Sauce.cook"),
            "Gnudi with Tomato-Butter Sauce"
        );
        assert_eq!(
            title_from_path("2025-12-01-Sun-Dried Tomato Pesto.cook"),
            "Sun-Dried Tomato Pesto"
        );
    }

    #[test]
    fn does_not_mistake_numbers_for_dates() {
        assert_eq!(title_from_path("2-minute-noodles.cook"), "2 Minute Noodles");
        assert_eq!(
            title_from_path("2025-holiday-cookies.cook"),
            "2025 Holiday Cookies"
        );
    }
}
