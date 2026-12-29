//! End-to-end behaviour of the GitHub indexer against a fake GitHub API.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use federation::config::sync;
use federation::db::{self, init_pool, run_migrations};
use federation::github::{GitHubConfig, GitHubIndexer};
use federation::indexer::{SearchIndex, SearchQuery};
use mockito::{Matcher, Mock, ServerGuard};
use serde_json::json;

/// A GitHub repository whose contents we control.
struct FakeRepo {
    server: ServerGuard,
    owner: String,
    repo: String,
    mocks: Vec<Mock>,
    commit: u32,
    /// Whether GitHub says that the file list is incomplete
    truncated: bool,
}

fn sha(text: &str) -> String {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

impl FakeRepo {
    async fn new(owner: &str, repo: &str) -> Self {
        Self {
            server: mockito::Server::new_async().await,
            owner: owner.to_string(),
            repo: repo.to_string(),
            mocks: Vec::new(),
            commit: 0,
            truncated: false,
        }
    }

    fn url(&self) -> String {
        format!("https://github.com/{}/{}", self.owner, self.repo)
    }

    fn config(&self) -> GitHubConfig {
        GitHubConfig {
            api_base_url: self.server.url(),
            raw_base_url: self.server.url(),
            ..GitHubConfig::default()
        }
    }

    /// Replace the repository contents with `files` (path, content) in a new commit.
    async fn set_files(&mut self, files: &[(&str, &str)]) {
        for mock in self.mocks.drain(..) {
            mock.remove_async().await;
        }
        self.commit += 1;
        let commit_sha = format!("commit{}", self.commit);
        let tree_sha = format!("tree{}", self.commit);
        let api = format!("/repos/{}/{}", self.owner, self.repo);

        let repo_json = json!({
            "id": 1, "name": self.repo, "full_name": format!("{}/{}", self.owner, self.repo),
            "owner": {"login": self.owner, "id": 1}, "default_branch": "main",
            "description": null, "html_url": self.url(), "archived": false
        });
        self.mount("GET", &api, repo_json.to_string()).await;

        let reference = json!({
            "ref": "refs/heads/main", "node_id": "n", "url": "u",
            "object": {"sha": commit_sha, "type": "commit", "url": "u"}
        });
        self.mount(
            "GET",
            &format!("{api}/git/refs/heads/main"),
            reference.to_string(),
        )
        .await;

        let commit = json!({
            "sha": commit_sha, "url": "u", "html_url": "u",
            "commit": {"message": "m", "tree": {"sha": tree_sha, "url": "u"}}
        });
        self.mount(
            "GET",
            &format!("{api}/commits/{commit_sha}"),
            commit.to_string(),
        )
        .await;

        let entries: Vec<_> = files
            .iter()
            .map(|(path, content)| {
                json!({"path": path, "mode": "100644", "sha": sha(content), "size": content.len(), "type": "blob"})
            })
            .collect();
        let tree =
            json!({"sha": tree_sha, "url": "u", "tree": entries, "truncated": self.truncated});
        self.mount(
            "GET",
            &format!("{api}/git/trees/{tree_sha}"),
            tree.to_string(),
        )
        .await;

        for (path, content) in files {
            // The client percent-encodes the request path, so the mock must too.
            let raw = format!(
                "/{}/{}/main/{}",
                self.owner,
                self.repo,
                path.replace(' ', "%20")
            );
            self.mount("GET", &raw, content).await;
        }
    }

    async fn mount(&mut self, method: &str, path: &str, body: impl AsRef<[u8]>) {
        let mock = self
            .server
            .mock(method, path)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(body)
            .create_async()
            .await;
        self.mocks.push(mock);
    }
}

struct Harness {
    pool: db::DbPool,
    search: Arc<SearchIndex>,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Self {
        let pool = init_pool("sqlite::memory:").await.unwrap();
        run_migrations(&pool).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let search = Arc::new(SearchIndex::new(dir.path()).unwrap());
        Self {
            pool,
            search,
            _dir: dir,
        }
    }

    fn indexer(&self, repo: &FakeRepo) -> GitHubIndexer {
        GitHubIndexer::new(repo.config(), self.pool.clone(), self.search.clone()).unwrap()
    }

    async fn titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = db::recipes::list_all_recipes(&self.pool, 100, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.title)
            .collect();
        titles.sort();
        titles
    }

    fn search_ids(&self, q: &str) -> Vec<i64> {
        let query = SearchQuery {
            q: q.to_string(),
            page: 1,
            limit: 10,
            locale: None,
        };
        let mut ids: Vec<i64> = self
            .search
            .search(&query, 100)
            .unwrap()
            .results
            .iter()
            .map(|r| r.recipe_id)
            .collect();
        ids.sort();
        ids
    }
}

#[tokio::test]
async fn title_comes_from_metadata_or_a_humanized_filename() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        (
            "recipes/2025-12-01-tiramisu-brownies.cook",
            "---\ntitle: Tiramisu Brownies Deluxe\n---\nMix @flour{1%cup}.\n",
        ),
        (
            "recipes/2025-12-04-cottage_cheese-gnocchi.cook",
            "Boil @gnocchi{} until they float.\n",
        ),
    ])
    .await;

    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    assert_eq!(
        h.titles().await,
        vec!["Cottage Cheese Gnocchi", "Tiramisu Brownies Deluxe"]
    );
}

#[tokio::test]
async fn a_file_that_is_not_clean_utf8_is_still_indexed() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    let marked = "\u{feff}---\ntitle: Marked Soup\n---\nBoil @leek{}.\n";
    repo.set_files(&[("a.cook", marked), ("b.cook", "")]).await;
    // Serve bytes that are not UTF-8 for the file mounted last.
    repo.mocks.pop().unwrap().remove_async().await;
    repo.mount(
        "GET",
        "/alice/recipes/main/b.cook",
        b"Fry @jalape\xf1o{}.\n",
    )
    .await;

    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    assert_eq!(h.titles().await, vec!["B", "Marked Soup"]);
    assert_eq!(h.search_ids("fry").len(), 1);
}

#[tokio::test]
async fn a_file_that_failed_is_retried_without_a_new_commit() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[("a.cook", "Boil @leek{}.\n"), ("b.cook", "Fry @egg{}.\n")])
        .await;
    repo.mocks.pop().unwrap().remove_async().await;
    let indexer = h.indexer(&repo);

    let feed = indexer.add_repository(&repo.url()).await.unwrap();
    assert_eq!(h.titles().await, vec!["A"]);

    repo.mount("GET", "/alice/recipes/main/b.cook", "Fry @egg{}.\n")
        .await;
    assert_eq!(indexer.index_repository(feed).await.unwrap(), 2);
    assert_eq!(h.titles().await, vec!["A", "B"]);
    assert_eq!(h.search_ids("fry").len(), 1);

    // Everything is imported now, so the commit is not looked at again.
    assert_eq!(indexer.index_repository(feed).await.unwrap(), 0);
}

#[tokio::test]
async fn an_interrupted_import_is_completed_by_the_next_sync() {
    // Fail at each table written after the recipe itself.
    for table in ["github_recipes", "recipe_ingredients", "recipe_tags"] {
        let h = Harness::new().await;
        let mut repo = FakeRepo::new("alice", "recipes").await;
        repo.set_files(&[(
            "a.cook",
            "---\ntags: [winter]\n---\nBoil @leek{} in @water{}.\n",
        )])
        .await;
        let indexer = h.indexer(&repo);
        sqlx::query(&format!(
            "CREATE TRIGGER fail BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'full'); END"
        ))
        .execute(&h.pool)
        .await
        .unwrap();

        let feed = indexer.add_repository(&repo.url()).await.unwrap();
        assert!(h.search_ids("boil").is_empty(), "{table}");

        sqlx::query("DROP TRIGGER fail")
            .execute(&h.pool)
            .await
            .unwrap();
        indexer.index_repository(feed).await.unwrap();

        let ids = h.search_ids("boil");
        assert_eq!(ids.len(), 1, "{table}");
        assert_eq!(h.titles().await, vec!["A"], "{table}");
        let ingredients = db::ingredients::get_recipe_ingredients(&h.pool, ids[0])
            .await
            .unwrap();
        assert_eq!(ingredients.len(), 2, "{table}");
        let tags = db::tags::get_tags_for_recipe(&h.pool, ids[0])
            .await
            .unwrap();
        assert_eq!(tags, vec!["winter"], "{table}");
    }
}

#[tokio::test]
async fn a_forced_backfill_lets_the_next_sync_find_missing_files() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        ("a.cook", "Bake @flour{}.\n"),
        ("b.cook", "Boil @rice{}.\n"),
    ])
    .await;
    let indexer = h.indexer(&repo);
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();

    // As left by an older version when the download of b.cook failed.
    sqlx::query("DELETE FROM recipes WHERE title = 'B'")
        .execute(&h.pool)
        .await
        .unwrap();
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A"]);

    federation::cli::commands::backfill_locales(&h.pool, &h.search, false)
        .await
        .unwrap();
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A"], "only --force rechecks");

    federation::cli::commands::backfill_locales(&h.pool, &h.search, true)
        .await
        .unwrap();
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B"]);
}

#[tokio::test]
async fn a_file_name_with_url_characters_is_downloaded() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[("Soup #2 100%?.cook", "")]).await;
    repo.mocks.pop().unwrap().remove_async().await;
    repo.mount(
        "GET",
        "/alice/recipes/main/Soup%20%232%20100%25%3F.cook",
        "Boil @leek{}.\n",
    )
    .await;

    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    assert_eq!(h.search_ids("boil").len(), 1);
}

#[tokio::test]
async fn only_so_much_of_a_repository_is_indexed() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    let large = format!("Stir. -- {}\n", "x".repeat(200));
    repo.set_files(&[
        ("a.cook", "Bake @flour{}.\n"),
        ("b.cook", large.as_str()),
        ("c.cook", "Boil @rice{}.\n"),
        ("d.cook", "Fry @egg{}.\n"),
    ])
    .await;
    let with_limits = |limit: fn(&mut GitHubConfig)| {
        let mut config = repo.config();
        limit(&mut config);
        GitHubIndexer::new(config, h.pool.clone(), h.search.clone()).unwrap()
    };

    // The large file is passed over; the third small one is one too many.
    let indexer = with_limits(|config| {
        config.max_file_size_bytes = 100;
        config.max_files_per_repo = 2;
    });
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "C"]);

    let forget_commit = || async {
        sqlx::query("UPDATE github_feeds SET last_commit_sha = NULL")
            .execute(&h.pool)
            .await
            .unwrap();
    };
    forget_commit().await;
    let indexer = with_limits(|_| {});
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B", "C", "D"]);

    // Recipes past a limit stay as long as their files do.
    forget_commit().await;
    let indexer = with_limits(|config| config.max_bytes_per_repo = 20);
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B", "C", "D"]);
}

#[tokio::test]
async fn a_changed_file_refreshes_title_content_and_image() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[("Cake.cook", "Bake @flour{1%cup}.\n")])
        .await;
    let feed_id = h.indexer(&repo).add_repository(&repo.url()).await.unwrap();
    assert_eq!(h.titles().await, vec!["Cake"]);
    let before = db::recipes::list_all_recipes(&h.pool, 100, 0)
        .await
        .unwrap()
        .remove(0);

    repo.set_files(&[
        (
            "Cake.cook",
            "---\ntitle: Lemon Cake\n---\nBake @lemon{1}.\n",
        ),
        ("Cake.png", "png"),
    ])
    .await;
    h.indexer(&repo).index_repository(feed_id).await.unwrap();

    let after = db::recipes::get_recipe(&h.pool, before.id).await.unwrap();
    assert_eq!(after.title, "Lemon Cake");
    assert!(after.content.unwrap().contains("@lemon"));
    assert!(after.image_url.unwrap().ends_with("/Cake.png"));
    assert_ne!(after.content_hash, before.content_hash);
    assert_eq!(h.search_ids("lemon"), vec![before.id]);
    assert!(
        h.search_ids("flour").is_empty(),
        "stale content must leave the index"
    );
}

/// The stored image URLs by recipe title, without the server's address.
async fn images(h: &Harness, repo: &FakeRepo) -> Vec<(String, Option<String>)> {
    let base = format!("{}/alice/recipes/main/", repo.server.url());
    let mut images: Vec<_> = db::recipes::list_all_recipes(&h.pool, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.title, r.image_url.map(|url| url.replace(&base, ""))))
        .collect();
    images.sort();
    images
}

fn image(title: &str, url: Option<&str>) -> (String, Option<String>) {
    (title.to_string(), url.map(str::to_string))
}

#[tokio::test]
async fn an_unchanged_recipe_follows_the_images_of_its_repository() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    let cake = ("Cake.cook", "Bake @flour{}.\n");
    let soup = (
        "Soup.cook",
        "---\nimage: https://example.com/soup.jpg\n---\nBoil.\n",
    );
    repo.set_files(&[cake, soup]).await;
    let indexer = h.indexer(&repo);
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();

    // As left by a version that did not read the image of a recipe.
    sqlx::query("UPDATE recipes SET image_url = NULL")
        .execute(&h.pool)
        .await
        .unwrap();
    repo.set_files(&[cake, soup, ("Cake.jpg", "jpg")]).await;
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(
        images(&h, &repo).await,
        vec![
            image("Cake", Some("Cake.jpg")),
            image("Soup", Some("https://example.com/soup.jpg")),
        ]
    );

    repo.set_files(&[cake, soup]).await;
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(images(&h, &repo).await[0], image("Cake", None));
}

#[tokio::test]
async fn a_cut_off_file_list_takes_no_images_away() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    let cake = ("Cake.cook", "Bake @flour{}.\n");
    repo.set_files(&[cake, ("Cake.jpg", "jpg")]).await;
    let indexer = h.indexer(&repo);
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();

    repo.truncated = true;
    repo.set_files(&[cake]).await;
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(
        images(&h, &repo).await,
        vec![image("Cake", Some("Cake.jpg"))]
    );
}

#[tokio::test]
async fn a_declared_image_is_looked_up_in_the_repository() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        ("d/beside.cook", "---\nimage: pics/a.jpg\n---\nStir.\n"),
        ("d/pics/a.jpg", "jpg"),
        ("d/root.cook", "---\nimage: images/b.jpg\n---\nStir.\n"),
        ("images/b.jpg", "jpg"),
        ("d/slash.cook", "---\nimage: /images/b.jpg\n---\nStir.\n"),
        ("d/up.cook", "---\nimage: ../images/b.jpg\n---\nStir.\n"),
        ("d/missing.cook", "---\nimage: gone.jpg\n---\nStir.\n"),
        ("d/sibling.cook", "---\nimage: gone.jpg\n---\nStir.\n"),
        ("d/sibling.png", "png"),
        ("d/hash.cook", "---\nimage: 'no #1.jpg'\n---\nStir.\n"),
        ("d/no #1.jpg", "jpg"),
        ("d/encoded.cook", "---\nimage: no%20%231.jpg\n---\nStir.\n"),
    ])
    .await;
    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    assert_eq!(
        images(&h, &repo).await,
        vec![
            image("Beside", Some("d/pics/a.jpg")),
            image("Encoded", Some("d/no %231.jpg")),
            image("Hash", Some("d/no %231.jpg")),
            image("Missing", None),
            image("Root", Some("images/b.jpg")),
            image("Sibling", Some("d/sibling.png")),
            image("Slash", Some("images/b.jpg")),
            image("Up", Some("images/b.jpg")),
        ]
    );
}

#[tokio::test]
async fn a_file_removed_from_the_repository_is_removed_from_db_and_search() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        ("old/Caesar Salad.cook", "Toss @lettuce{}.\n"),
        ("Soup.cook", "Simmer @stock{}.\n"),
    ])
    .await;
    let feed_id = h.indexer(&repo).add_repository(&repo.url()).await.unwrap();
    assert_eq!(h.search_ids("lettuce").len(), 1);

    repo.set_files(&[("Soup.cook", "Simmer @stock{}.\n")]).await;
    h.indexer(&repo).index_repository(feed_id).await.unwrap();

    assert_eq!(h.titles().await, vec!["Soup"]);
    assert!(h.search_ids("lettuce").is_empty());
    let github_rows = db::github::list_github_recipes_by_feed(&h.pool, feed_id)
        .await
        .unwrap();
    assert_eq!(github_rows.len(), 1);
    assert_eq!(github_rows[0].file_path, "Soup.cook");
}

#[tokio::test]
async fn a_moved_file_keeps_its_recipe() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        ("Soup.cook", "Simmer @stock{}.\n"),
        ("Stew.cook", "Braise @beef{}.\n"),
    ])
    .await;
    let indexer = h.indexer(&repo);
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();
    let (soup, stew) = (h.search_ids("stock"), h.search_ids("beef"));

    // One is put in a folder, the other renamed, which changes its title.
    repo.set_files(&[
        ("starters/Soup.cook", "Simmer @stock{}.\n"),
        ("Goulash.cook", "Braise @beef{}.\n"),
    ])
    .await;
    indexer.index_repository(feed_id).await.unwrap();

    assert_eq!(h.titles().await, vec!["Goulash", "Soup"]);
    assert_eq!(h.search_ids("stock"), soup);
    assert_eq!(h.search_ids("goulash"), stew);
    let recipe = db::recipes::get_recipe(&h.pool, soup[0]).await.unwrap();
    assert_eq!(recipe.external_id, "starters/Soup.cook");
    assert!(recipe.enclosure_url.ends_with("/main/starters/Soup.cook"));
    assert!(recipe.source_url.unwrap().ends_with("/starters/Soup.cook"));
}

#[tokio::test]
async fn a_cut_off_file_list_removes_nothing() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[
        ("a.cook", "Bake @flour{}.\n"),
        ("b.cook", "Boil @rice{}.\n"),
    ])
    .await;
    let indexer = h.indexer(&repo);
    let feed_id = indexer.add_repository(&repo.url()).await.unwrap();

    repo.truncated = true;
    repo.set_files(&[("a.cook", "Bake @flour{}.\n")]).await;
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B"]);

    repo.truncated = false;
    repo.set_files(&[("a.cook", "Bake @flour{}.\n")]).await;
    indexer.index_repository(feed_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A"]);
}

/// Apply a configuration with these repositories, as at startup.
async fn configure(h: &Harness, repos: &[(&FakeRepo, bool)]) -> i64 {
    let mut yaml = "version: 1\nfeeds:\n".to_string();
    for (repo, enabled) in repos {
        yaml += &format!(
            "  - url: \"{}\"\n    title: \"{}\"\n    feed_type: github\n    enabled: {enabled}\n    \
             added_by: \"@tester\"\n    added_at: \"2025-10-13\"\n",
            repo.url(),
            repo.owner
        );
        if !enabled {
            yaml += "    disabled_at: \"2025-10-14\"\n    disabled_by: \"@tester\"\n";
        }
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let config = federation::config::feeds::FeedConfig::from_file(file.path()).unwrap();
    sync::sync_feeds_from_config(&h.pool, &config)
        .await
        .unwrap();
    sync::remove_recipes_of_disabled_feeds(&h.pool, &h.search, &config)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_disabled_repository_leaves_the_site_and_is_not_synced() {
    let h = Harness::new().await;
    let mut alice = FakeRepo::new("alice", "recipes").await;
    let mut bob = FakeRepo::new("bob", "recipes").await;
    alice
        .set_files(&[
            ("a.cook", "Bake @flour{}.\n"),
            ("b.cook", "Boil @rice{}.\n"),
        ])
        .await;
    // b.cook is a copy, so only alice's is imported.
    bob.set_files(&[("b.cook", "Boil @rice{}.\n"), ("c.cook", "Fry @egg{}.\n")])
        .await;
    let alice_id = h
        .indexer(&alice)
        .add_repository(&alice.url())
        .await
        .unwrap();
    let bob_id = h.indexer(&bob).add_repository(&bob.url()).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B", "C"]);
    let synced = || async {
        let mut ids: Vec<i64> = h
            .indexer(&bob)
            .list_repositories()
            .await
            .unwrap()
            .iter()
            .map(|repo| repo.id)
            .collect();
        ids.sort();
        ids
    };

    assert_eq!(configure(&h, &[(&alice, true), (&bob, true)]).await, 0);
    assert_eq!(synced().await, vec![alice_id, bob_id]);

    // Missing from the configuration: no longer synced, but nothing is lost.
    assert_eq!(configure(&h, &[(&bob, true)]).await, 0);
    assert_eq!(synced().await, vec![bob_id]);
    assert_eq!(h.titles().await, vec!["A", "B", "C"]);

    // Switched off: the recipes go, and bob's copy takes the place of alice's.
    assert_eq!(configure(&h, &[(&alice, false), (&bob, true)]).await, 2);
    assert_eq!(synced().await, vec![bob_id]);
    assert_eq!(h.titles().await, vec!["C"]);
    assert!(h.search_ids("flour").is_empty());
    h.indexer(&bob).index_repository(bob_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["B", "C"]);
    assert_eq!(configure(&h, &[(&alice, false), (&bob, true)]).await, 0);

    // Switched on again: they come back without a new commit.
    configure(&h, &[(&alice, true), (&bob, true)]).await;
    assert_eq!(synced().await, vec![alice_id, bob_id]);
    h.indexer(&alice).index_repository(alice_id).await.unwrap();
    assert_eq!(h.titles().await, vec!["A", "B", "C"]);
    assert_eq!(h.search_ids("flour").len(), 1);
}

#[tokio::test]
async fn identical_recipe_at_a_second_path_is_indexed_once() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    let content = "---\ntitle: Tiramisu Brownies\n---\nLayer @mascarpone{}.\n";
    // Many copies, so that concurrent processing cannot slip a duplicate past
    // the check by luck of timing.
    let paths: Vec<String> = (0..20)
        .map(|i| format!("build{i}/recipes/tiramisu-brownies.cook"))
        .collect();
    let files: Vec<(&str, &str)> = paths.iter().map(|p| (p.as_str(), content)).collect();
    repo.set_files(&files).await;

    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    assert_eq!(h.titles().await, vec!["Tiramisu Brownies"]);
    assert_eq!(h.search_ids("mascarpone").len(), 1);
}

#[tokio::test]
async fn identical_recipe_in_a_fork_is_indexed_once() {
    let h = Harness::new().await;
    let content = "---\ntitle: Tiramisu Brownies\n---\nLayer @mascarpone{}.\n";
    let mut upstream = FakeRepo::new("alice", "recipes").await;
    upstream
        .set_files(&[("tiramisu-brownies.cook", content)])
        .await;
    let mut fork = FakeRepo::new("bob", "recipes").await;
    fork.set_files(&[("tiramisu-brownies.cook", content)]).await;

    h.indexer(&upstream)
        .add_repository(&upstream.url())
        .await
        .unwrap();
    h.indexer(&fork).add_repository(&fork.url()).await.unwrap();

    assert_eq!(h.titles().await, vec!["Tiramisu Brownies"]);
    assert_eq!(h.search_ids("mascarpone").len(), 1);
}

#[tokio::test]
async fn indexed_recipes_carry_tags_and_feed_title() {
    use federation::indexer::filters::{SearchFilters, SortOrder};

    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[(
        "Brownies.cook",
        "---\ntags: [desserts, chocolate]\n---\nMelt @chocolate{200%g}.\n",
    )])
    .await;
    h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    let query = SearchQuery {
        q: String::new(),
        page: 1,
        limit: 10,
        locale: None,
    };
    let filters = SearchFilters {
        tags: vec!["dessert".to_string()],
        ..SearchFilters::default()
    };
    let results = h
        .search
        .search_with(&query, &filters, SortOrder::Relevance, 100)
        .unwrap();

    assert_eq!(results.results.len(), 1);
    // The fake repository has no description, so the feed is titled by its full name.
    assert_eq!(
        results.results[0].feed_title.as_deref(),
        Some("alice/recipes")
    );
}

#[tokio::test]
async fn metadata_servings_time_and_difficulty_are_stored_and_filterable() {
    use federation::indexer::filters::{SearchFilters, SortOrder};

    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[(
        "Stew.cook",
        "---\nservings: 4\ntime: 1h 30min\ndifficulty: Medium\n---\nSimmer @beef{500%g}.\n",
    )])
    .await;
    let feed_id = h.indexer(&repo).add_repository(&repo.url()).await.unwrap();

    let recipe = db::recipes::list_all_recipes(&h.pool, 100, 0)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(recipe.servings, Some(4));
    assert_eq!(recipe.total_time_minutes, Some(90));
    assert_eq!(recipe.difficulty.as_deref(), Some("medium"));

    let query = SearchQuery {
        q: String::new(),
        page: 1,
        limit: 10,
        locale: None,
    };
    let matching = SearchFilters {
        max_time: Some(90),
        min_servings: Some(4),
        difficulty: Some("medium".to_string()),
        ..SearchFilters::default()
    };
    let found = h
        .search
        .search_with(&query, &matching, SortOrder::Relevance, 100)
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].recipe_id, recipe.id);

    let too_slow = SearchFilters {
        max_time: Some(60),
        ..SearchFilters::default()
    };
    assert!(h
        .search
        .search_with(&query, &too_slow, SortOrder::Relevance, 100)
        .unwrap()
        .results
        .is_empty());

    // The file is the only source: an edit that drops a key clears the column.
    repo.set_files(&[("Stew.cook", "---\nservings: 6\n---\nSimmer @beef{500%g}.\n")])
        .await;
    h.indexer(&repo).index_repository(feed_id).await.unwrap();

    let after = db::recipes::get_recipe(&h.pool, recipe.id).await.unwrap();
    assert_eq!(after.servings, Some(6));
    assert_eq!(after.total_time_minutes, None);
    assert_eq!(after.difficulty, None);
}

#[tokio::test]
async fn an_update_that_does_not_parse_keeps_the_stored_facts() {
    let h = Harness::new().await;
    let mut repo = FakeRepo::new("alice", "recipes").await;
    repo.set_files(&[(
        "Stew.cook",
        "---\nservings: 4\ntime: 1h 30min\ndifficulty: Medium\n---\nSimmer @beef{500%g}.\n",
    )])
    .await;
    let feed_id = h.indexer(&repo).add_repository(&repo.url()).await.unwrap();
    let recipe = db::recipes::list_all_recipes(&h.pool, 100, 0)
        .await
        .unwrap()
        .remove(0);

    // `@salt{%}` is a cooklang parse error.
    let broken = "---\nservings: 6\n---\nSimmer @beef{500%g} and @salt{%}.\n";
    assert!(federation::indexer::parse_cooklang_full(broken).is_err());
    repo.set_files(&[("Stew.cook", broken)]).await;
    h.indexer(&repo).index_repository(feed_id).await.unwrap();

    let after = db::recipes::get_recipe(&h.pool, recipe.id).await.unwrap();
    assert_eq!(after.content.as_deref(), Some(broken), "the update did run");
    assert_eq!(after.servings, Some(4));
    assert_eq!(after.total_time_minutes, Some(90));
    assert_eq!(after.difficulty.as_deref(), Some("medium"));
}
