use askama::Template;
use axum::{
    extract::{Path, Query, RawQuery, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::sync::LazyLock;
use tokio::sync::Semaphore;

use crate::{
    api::filters::FilterParams,
    api::handlers::AppState,
    api::query::ValidatedQuery,
    db::{self, models::Recipe},
    error::Error,
    indexer::cooklang_parser::parse_recipe_for_view,
    indexer::filters::{normalize_difficulty, SortOrder},
    indexer::search::{SearchQuery, SearchResults},
    utils::{limits, run_blocking},
    Result,
};

/// Deserialize optional string, treating empty strings as None
fn deserialize_optional_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => Ok(Some(s.to_string())),
    }
}

/// Search page template
#[derive(Template)]
#[template(path = "search.html")]
struct SearchTemplate {
    query: String,
    locale: String,
    locales: Vec<LocaleOption>,
    results: Vec<RecipeCardData>,
    total: usize,
    page: usize,
    total_pages: usize,
    recent_recipes: Vec<RecipeCardData>,
    /// True when the page shows search results rather than the landing view.
    searching: bool,
    form: FilterForm,
    filters_active: bool,
    /// URL-encoded `key=value&...` of the current search, without `page`.
    pagination_query: String,
    /// Link to the same search with every structured filter removed.
    clear_filters_href: String,
    /// Why the search could not run (bad filter or malformed query), shown
    /// inline next to the search box. Empty when there is no error.
    error_message: String,
}

/// Current structured-filter values, echoed back into the search form.
#[derive(Clone)]
#[allow(dead_code)] // Fields are used by Askama templates
struct FilterForm {
    tags: String,
    include_ingredients: String,
    exclude_ingredients: String,
    max_time: String,
    min_servings: String,
    max_servings: String,
    difficulty: String,
    feed_id: String,
    sort: String,
    /// A `max_time` the dropdown does not offer, shown as an extra selected
    /// option so resubmitting the form keeps it.
    extra_max_time: Option<ExtraOption>,
    /// Likewise for a `difficulty` other than easy/medium/hard.
    extra_difficulty: Option<ExtraOption>,
}

/// A dropdown option for a value the form does not offer by default.
#[derive(Clone)]
#[allow(dead_code)] // Fields are used by Askama templates
struct ExtraOption {
    value: String,
    label: String,
}

/// `max_time` values the search form's dropdown offers.
const OFFERED_MAX_TIMES: [&str; 3] = ["15", "30", "60"];
/// `difficulty` values the search form's dropdown offers.
const OFFERED_DIFFICULTIES: [&str; 3] = ["easy", "medium", "hard"];

impl FilterForm {
    fn from_params(params: &FilterParams) -> Self {
        let value =
            |field: &Option<String>| field.as_deref().unwrap_or_default().trim().to_string();
        let max_time = value(&params.max_time);
        // Normalised the way the search filter reads it.
        let difficulty = normalize_difficulty(&value(&params.difficulty));
        let extra_max_time = (!max_time.is_empty()
            && !OFFERED_MAX_TIMES.contains(&max_time.as_str()))
        .then(|| ExtraOption {
            label: match max_time.parse::<u64>() {
                Ok(minutes) => format!("{minutes} minutes or less"),
                Err(_) => max_time.clone(),
            },
            value: max_time.clone(),
        });
        let extra_difficulty = (!difficulty.is_empty()
            && !OFFERED_DIFFICULTIES.contains(&difficulty.as_str()))
        .then(|| ExtraOption {
            value: difficulty.clone(),
            label: difficulty.clone(),
        });
        Self {
            tags: value(&params.tags),
            include_ingredients: value(&params.include_ingredients),
            exclude_ingredients: value(&params.exclude_ingredients),
            max_time,
            min_servings: value(&params.min_servings),
            max_servings: value(&params.max_servings),
            difficulty,
            feed_id: value(&params.feed_id),
            sort: value(&params.sort),
            extra_max_time,
            extra_difficulty,
        }
    }
}

/// `key=value&...` with URL-encoded values.
fn encode_query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencoding::encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// One entry in the language filter dropdown.
#[derive(Clone)]
#[allow(dead_code)] // Fields are used by Askama templates
struct LocaleOption {
    code: String,
    name: String,
    count: i64,
}

#[derive(Clone)]
#[allow(dead_code)] // Fields are used by Askama templates
struct RecipeCardData {
    id: i64,
    title: String,
    summary: String,
    tags: Vec<String>,
    servings: String,
    total_time_minutes: String,
    difficulty: String,
    image_url: String,
    source_url: String,
    locale_name: String,
}

/// Cards for a list page. Limits the fields again, although new recipes are
/// stored within the limits, because older ones may not be.
fn recipe_cards(recipes: Vec<Recipe>, mut tags: HashMap<i64, Vec<String>>) -> Vec<RecipeCardData> {
    let number = |value: Option<i64>| value.map(|n| n.to_string()).unwrap_or_default();
    let url = |value: Option<String>| {
        let url = value.as_deref().and_then(limits::web_url);
        url.unwrap_or_default().to_string()
    };
    recipes
        .into_iter()
        .map(|recipe| RecipeCardData {
            id: recipe.id,
            title: limits::shorten(&recipe.title, limits::MAX_TITLE_CHARS).into_owned(),
            summary: limits::shorten(
                recipe.summary.as_deref().unwrap_or_default(),
                limits::MAX_SUMMARY_CHARS,
            )
            .into_owned(),
            tags: tags.remove(&recipe.id).unwrap_or_default(),
            servings: number(recipe.servings),
            total_time_minutes: number(recipe.total_time_minutes),
            difficulty: recipe.difficulty.unwrap_or_default(),
            image_url: url(recipe.image_url),
            source_url: url(recipe.source_url),
            locale_name: recipe
                .locale
                .as_deref()
                .and_then(crate::indexer::locale::display_name)
                .unwrap_or_default(),
        })
        .collect()
}

#[derive(Deserialize)]
pub struct SearchParams {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    q: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    locale: Option<String>,
    #[serde(default = "default_page")]
    page: usize,
    /// The same structured filters as `GET /api/search`.
    #[serde(flatten)]
    filters: FilterParams,
}

fn default_page() -> usize {
    1
}

impl SearchParams {
    /// Only the search box and language of a query string that did not
    /// deserialize (first value of each), so the error page keeps them.
    fn search_box_only(raw_query: &str) -> Self {
        let mut params = Self {
            q: None,
            locale: None,
            page: default_page(),
            filters: FilterParams::default(),
        };
        for (key, value) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            let slot = match key.as_ref() {
                "q" => &mut params.q,
                "locale" => &mut params.locale,
                _ => continue,
            };
            if slot.is_none() && !value.is_empty() {
                *slot = Some(value.into_owned());
            }
        }
        params
    }
}

/// GET / - Search page
pub async fn index(
    State(state): State<AppState>,
    params: std::result::Result<ValidatedQuery<SearchParams>, Error>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response> {
    // A bad filter, a query string that does not deserialize (`page=abc`, a
    // repeated key) or a malformed query is the user's typo, not a failure:
    // the page is re-rendered with the message next to the search box and the
    // input kept, instead of the API's JSON error body.
    let mut error_message = String::new();
    let mut error_status = StatusCode::BAD_REQUEST;
    let params = match params {
        Ok(ValidatedQuery(params)) => params,
        Err(Error::Validation(message)) => {
            error_message = message;
            SearchParams::search_box_only(raw_query.as_deref().unwrap_or_default())
        }
        Err(other) => return Err(other),
    };
    let query = params.q.clone().unwrap_or_default();
    let locale = params.locale.clone().unwrap_or_default();

    let parsed = if !error_message.is_empty() {
        None
    } else {
        match params.filters.parse() {
            Ok(parsed) => Some(parsed),
            Err(Error::Validation(message)) => {
                error_message = message;
                None
            }
            Err(other) => return Err(other),
        }
    };
    let filters_active = match &parsed {
        Some((filters, sort)) => !filters.is_empty() || *sort != SortOrder::Relevance,
        None => !params.filters.query_pairs().is_empty(),
    };
    let searching = !query.is_empty() || !locale.is_empty() || filters_active;

    // Language filter options: one entry per language, most common first.
    // Regional codes ("en-US") are folded into their base language ("en") so the
    // dropdown lists one entry per language; shared with `GET /api/facets`.
    let locales = crate::api::facets::language_facets(&state.pool)
        .await?
        .into_iter()
        .map(|facet| LocaleOption {
            code: facet.code,
            name: facet.name,
            count: facet.count,
        })
        .collect::<Vec<_>>();

    let search_results = match &parsed {
        Some((filters, sort)) if searching => {
            let search_query = SearchQuery {
                q: query.clone(),
                page: params.page,
                limit: state.settings.pagination.web_default_limit,
                locale: params.locale.clone(),
            };
            let search = state
                .search_index
                .search_in_background(
                    search_query,
                    filters.clone(),
                    *sort,
                    state.settings.pagination.max_search_results,
                )
                .await;
            match search {
                Ok(results) => Some(results),
                Err(Error::Unavailable(message)) => {
                    error_message = message;
                    error_status = StatusCode::SERVICE_UNAVAILABLE;
                    None
                }
                Err(Error::Validation(message)) => {
                    error_message = message;
                    None
                }
                Err(other) => return Err(other),
            }
        }
        _ => None,
    };

    let (results, total, total_pages) = match search_results {
        None => (vec![], 0, 0),
        Some(SearchResults {
            results: hits,
            total,
            total_pages,
            ..
        }) => {
            // Batch fetch tags for all recipes (avoid N+1 query problem)
            let recipe_ids: Vec<i64> = hits.iter().map(|r| r.recipe_id).collect();
            let tags_map = db::tags::get_tags_for_recipes(&state.pool, &recipe_ids).await?;

            let recipes = db::recipes::list_recipes_by_ids(&state.pool, &recipe_ids).await?;
            let results = recipe_cards(recipes, tags_map);

            (results, total, total_pages)
        }
    };

    // Fetch recently indexed recipes for the homepage
    let recent_recipes = if !searching {
        let recipes = db::recipes::list_recently_indexed(&state.pool, 6).await?;
        let recipe_ids: Vec<i64> = recipes.iter().map(|r| r.id).collect();
        let tags_map = db::tags::get_tags_for_recipes(&state.pool, &recipe_ids).await?;

        recipe_cards(recipes, tags_map)
    } else {
        vec![]
    };

    // Links: pagination keeps every parameter; "Clear filters" keeps q and locale.
    let mut base_pairs: Vec<(&str, &str)> = Vec::new();
    if !query.is_empty() {
        base_pairs.push(("q", query.as_str()));
    }
    if !locale.is_empty() {
        base_pairs.push(("locale", locale.as_str()));
    }
    let clear_filters_href = format!("/?{}", encode_query(&base_pairs));
    let mut all_pairs = base_pairs.clone();
    all_pairs.extend(params.filters.query_pairs());
    let pagination_query = encode_query(&all_pairs);

    let status = if error_message.is_empty() {
        StatusCode::OK
    } else {
        error_status
    };

    let template = SearchTemplate {
        query,
        locale,
        locales,
        results,
        total,
        page: params.page,
        total_pages,
        recent_recipes,
        searching,
        form: FilterForm::from_params(&params.filters),
        filters_active,
        pagination_query,
        clear_filters_href,
        error_message,
    };

    let html = template
        .render()
        .map_err(|e| Error::Internal(format!("Template render failed: {e}")))?;
    Ok((status, Html(html)).into_response())
}

/// Recipe detail page template
#[derive(Template)]
#[template(path = "recipe.html")]
struct RecipeTemplate {
    recipe: RecipeData,
    schema_json: String,
    meta_description: String,
    canonical_url: String,
}

/// Meta-description text: the recipe summary when there is one, truncated to
/// search-snippet length on a character boundary; a generic line otherwise.
fn recipe_meta_description(title: &str, summary: &str) -> String {
    const MAX_LEN: usize = 155;
    let summary = summary.trim();
    if summary.is_empty() {
        return format!("{title} — a community Cooklang recipe: ingredients, steps, and the plain-text .cook source.");
    }
    if summary.chars().count() <= MAX_LEN {
        summary.to_string()
    } else {
        let truncated: String = summary.chars().take(MAX_LEN - 1).collect();
        format!("{}…", truncated.trim_end())
    }
}

#[derive(Clone)]
pub struct RecipeData {
    pub id: i64,
    pub title: String,
    pub summary: String,
    pub parsed_sections: Option<Vec<crate::indexer::cooklang_parser::RecipeSection>>,
    pub ingredients: Vec<IngredientData>,
    pub cookware: Vec<String>,
    pub tags: Vec<String>,
    pub servings: String,
    pub total_time_minutes: String,
    pub active_time_minutes: String,
    pub difficulty: String,
    pub image_url: String,
    pub source_url: String,
    pub feed: FeedData,
    pub metadata: Option<crate::indexer::cooklang_parser::RecipeMetadata>,
    pub locale: String,
    pub locale_name: String,
    pub locale_detected: bool,
}

#[derive(Clone)]
pub struct IngredientData {
    pub name: String,
    pub quantity: String,
    pub unit: String,
}

#[derive(Clone)]
pub struct FeedData {
    pub id: i64,
    pub title: String,
    pub author: String,
}

/// Recipes parsed for their pages at the same time: one per CPU core.
static PAGE_PARSES: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(2, |cores| cores.get()))
});

/// GET /recipes/:id - Recipe detail page
pub async fn recipe_detail(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse> {
    // Fetch recipe
    let recipe = db::recipes::get_recipe(&state.pool, id).await?;

    // Fetch feed
    let feed = db::feeds::get_feed(&state.pool, recipe.feed_id).await?;

    // Fetch tags (still from database for search/filtering purposes)
    let tags = db::tags::get_tags_for_recipe(&state.pool, id).await?;

    // Parse recipe content on-the-fly - all recipe data comes from here!
    let parsed_recipe = match recipe.content {
        Some(content) => {
            let _turn = PAGE_PARSES
                .acquire()
                .await
                .map_err(|e| Error::Internal(format!("Page parsing closed: {e}")))?;
            // A recipe the parser fails on is shown without its steps.
            run_blocking(move || parse_recipe_for_view(&content).ok())
                .await
                .unwrap_or_default()
        }
        None => None,
    };

    // Extract everything from parsed recipe (like cookcli does)
    let (parsed_sections, ingredients, cookware, metadata) = if let Some(ref parsed) = parsed_recipe
    {
        let ingredients = parsed
            .ingredients
            .iter()
            .map(|i| IngredientData {
                name: i.name.clone(),
                quantity: i.quantity.clone().unwrap_or_default(),
                unit: i.unit.clone().unwrap_or_default(),
            })
            .collect();

        let cookware = parsed.cookware.iter().map(|c| c.name.clone()).collect();

        (
            Some(parsed.sections.clone()),
            ingredients,
            cookware,
            parsed.metadata.clone(),
        )
    } else {
        (None, vec![], vec![], None)
    };

    let recipe_data = RecipeData {
        id: recipe.id,
        title: recipe.title,
        summary: recipe.summary.unwrap_or_default(),
        parsed_sections,
        ingredients,
        cookware,
        tags,
        servings: recipe.servings.map(|s| s.to_string()).unwrap_or_default(),
        total_time_minutes: recipe
            .total_time_minutes
            .map(|t| t.to_string())
            .unwrap_or_default(),
        active_time_minutes: recipe
            .active_time_minutes
            .map(|t| t.to_string())
            .unwrap_or_default(),
        difficulty: recipe.difficulty.unwrap_or_default(),
        image_url: recipe.image_url.unwrap_or_default(),
        source_url: recipe.source_url.unwrap_or_default(),
        feed: FeedData {
            id: feed.id,
            title: feed.title.unwrap_or_else(|| "Unknown Feed".to_string()),
            author: feed.author.unwrap_or_default(),
        },
        metadata,
        locale: recipe.locale.clone().unwrap_or_default(),
        locale_name: recipe
            .locale
            .as_deref()
            .and_then(crate::indexer::locale::display_name)
            .unwrap_or_default(),
        locale_detected: recipe.locale_source.as_deref() == Some("detected"),
    };

    let canonical_url = format!(
        "{}/recipes/{}",
        super::seo::base_url(&state),
        recipe_data.id
    );

    Ok(Html(render_recipe_page(recipe_data, canonical_url)?))
}

/// Render the recipe detail page, including its Schema.org JSON-LD block.
fn render_recipe_page(recipe_data: RecipeData, canonical_url: String) -> Result<String> {
    let schema = super::schema::recipe_to_schema_json(&recipe_data, &canonical_url);
    let schema_json = super::schema::json_ld_script_content(&schema);

    let meta_description = recipe_meta_description(&recipe_data.title, &recipe_data.summary);

    let template = RecipeTemplate {
        recipe: recipe_data,
        schema_json,
        meta_description,
        canonical_url,
    };

    template
        .render()
        .map_err(|e| Error::Internal(format!("Template render failed: {e}")))
}

/// Feeds page template
#[derive(Template)]
#[template(path = "feeds.html")]
struct FeedsTemplate {
    feeds: Vec<FeedCardData>,
    page: usize,
    total_pages: usize,
    stats: StatsData,
}

#[derive(Clone)]
struct FeedCardData {
    id: i64,
    url: String,
    title: String,
    author: String,
    status: String,
    recipe_count: i64,
    last_fetched_at: String,
}

#[derive(Clone)]
struct StatsData {
    total_feeds: i64,
    active_feeds: i64,
    total_recipes: i64,
    total_tags: i64,
}

#[derive(Deserialize)]
pub struct FeedListParams {
    #[serde(default = "default_page")]
    page: usize,
}

/// GET /feeds - Feeds management page
pub async fn feeds_page(
    State(state): State<AppState>,
    Query(params): Query<FeedListParams>,
) -> Result<impl IntoResponse> {
    let limit = state.settings.pagination.feed_page_size;
    let offset = (params.page.saturating_sub(1)) * limit;

    // Fetch feeds (include GitHub feeds for web display)
    let feeds =
        db::feeds::list_feeds_with_filter(&state.pool, None, limit as i64, offset as i64, false)
            .await?;
    let total = db::feeds::count_feeds(&state.pool, None).await?;
    let total_pages = (total as usize)
        .div_ceil(limit)
        .min(state.settings.pagination.max_pages);

    // Fetch stats
    let total_recipes = db::recipes::count_all_recipes(&state.pool).await?;
    let total_tags = db::tags::count_tags(&state.pool).await?;
    let active_feeds = db::feeds::count_feeds(&state.pool, Some("active")).await?;

    let stats = StatsData {
        total_feeds: total,
        active_feeds,
        total_recipes,
        total_tags,
    };

    // Convert feeds to cards
    let mut feed_cards = vec![];
    for feed in feeds {
        let recipe_count = db::recipes::count_recipes_by_feed(&state.pool, feed.id).await?;

        feed_cards.push(FeedCardData {
            id: feed.id,
            url: feed.url,
            title: feed.title.unwrap_or_else(|| "Untitled Feed".to_string()),
            author: feed.author.unwrap_or_default(),
            status: feed.status,
            recipe_count,
            last_fetched_at: feed
                .last_fetched_at
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default(),
        });
    }

    let template = FeedsTemplate {
        feeds: feed_cards,
        page: params.page,
        total_pages,
        stats,
    };

    Ok(Html(template.render().map_err(|e| {
        Error::Internal(format!("Template render failed: {e}"))
    })?))
}

/// Feed recipes page template
#[derive(Template)]
#[template(path = "feed_recipes.html")]
struct FeedRecipesTemplate {
    recipes: Vec<RecipeCardData>,
    page: usize,
    total_pages: usize,
    total: i64,
    feed_id: i64,
    feed_title: String,
}

#[derive(Deserialize)]
pub struct FeedRecipesParams {
    #[serde(default = "default_page")]
    page: usize,
}

/// GET /feeds/:id/recipes - Browse recipes from a specific feed
pub async fn feed_recipes_page(
    State(state): State<AppState>,
    Path(feed_id): Path<i64>,
    Query(params): Query<FeedRecipesParams>,
) -> Result<impl IntoResponse> {
    let limit = 24;
    let offset = (params.page.saturating_sub(1)) * limit;

    // Fetch recipes from this feed
    let recipes =
        db::recipes::list_recipes_by_feed(&state.pool, feed_id, limit as i64, offset as i64)
            .await?;
    let total = db::recipes::count_recipes_by_feed(&state.pool, feed_id).await?;
    let total_pages = (total as usize)
        .div_ceil(limit)
        .min(state.settings.pagination.max_pages);

    // Get feed title
    let feed = db::feeds::get_feed(&state.pool, feed_id).await?;
    let feed_title = feed.title.unwrap_or_else(|| "Unknown Feed".to_string());

    // Batch fetch tags for all recipes (avoid N+1 query problem)
    let recipe_ids: Vec<i64> = recipes.iter().map(|r| r.id).collect();
    let tags_map = db::tags::get_tags_for_recipes(&state.pool, &recipe_ids).await?;

    // Convert to card data
    let recipes = recipe_cards(recipes, tags_map);

    let template = FeedRecipesTemplate {
        recipes,
        page: params.page,
        total_pages,
        total,
        feed_id,
        feed_title,
    };

    Ok(Html(template.render().map_err(|e| {
        Error::Internal(format!("Template render failed: {e}"))
    })?))
}

/// About page template
#[derive(Template)]
#[template(path = "about.html")]
struct AboutTemplate {
    /// `API_RATE_LIMIT`: requests per second per client.
    api_rate_limit: u64,
    /// `API_MAX_LIMIT`: the largest `limit` the API accepts.
    api_max_limit: usize,
}

/// GET /about - About page
pub async fn about_page(State(state): State<AppState>) -> Result<impl IntoResponse> {
    let template = AboutTemplate {
        api_rate_limit: state.settings.server.api_rate_limit,
        api_max_limit: state.settings.pagination.api_max_limit,
    };
    Ok(Html(template.render().map_err(|e| {
        Error::Internal(format!("Template render failed: {e}"))
    })?))
}

/// Browse page template
#[derive(Template)]
#[template(path = "browse.html")]
struct BrowseTemplate {
    recipes: Vec<RecipeCardData>,
    page: usize,
    total_pages: usize,
    total: i64,
}

#[derive(Deserialize)]
pub struct BrowseParams {
    #[serde(default = "default_page")]
    page: usize,
}

/// GET /browse - Browse all recipes page
pub async fn browse_page(
    State(state): State<AppState>,
    Query(params): Query<BrowseParams>,
) -> Result<impl IntoResponse> {
    let limit = 24;
    let offset = (params.page.saturating_sub(1)) * limit;

    // Fetch all recipes
    let recipes = db::recipes::list_all_recipes(&state.pool, limit as i64, offset as i64).await?;
    let total = db::recipes::count_all_recipes(&state.pool).await?;
    let total_pages = (total as usize)
        .div_ceil(limit)
        .min(state.settings.pagination.max_pages);

    // Batch fetch tags for all recipes (avoid N+1 query problem)
    let recipe_ids: Vec<i64> = recipes.iter().map(|r| r.id).collect();
    let tags_map = db::tags::get_tags_for_recipes(&state.pool, &recipe_ids).await?;

    // Convert to card data
    let recipes = recipe_cards(recipes, tags_map);

    let template = BrowseTemplate {
        recipes,
        page: params.page,
        total_pages,
        total,
    };

    Ok(Html(template.render().map_err(|e| {
        Error::Internal(format!("Template render failed: {e}"))
    })?))
}

/// GET /recipes - Redirect to /browse
pub async fn recipes_redirect() -> impl IntoResponse {
    axum::response::Redirect::permanent("/browse")
}

/// Validate page template
#[derive(Template)]
#[template(path = "validate.html")]
struct ValidateTemplate {
    url: String,
    result: Option<ValidateResult>,
}

#[derive(Clone)]
struct ValidateResult {
    valid: bool,
    title: String,
    feed_type: String,
    entry_count: usize,
    sample_entries: Vec<String>,
    error: String,
}

#[derive(Deserialize)]
pub struct ValidateParams {
    #[serde(default)]
    url: String,
}

/// Feeds validated at the same time. Each one holds a connection and up to a
/// whole feed in memory.
static VALIDATIONS: Semaphore = Semaphore::const_new(32);

/// GET /validate - Validate feed page
pub async fn validate_page(Query(params): Query<ValidateParams>) -> Result<impl IntoResponse> {
    let result = if params.url.is_empty() {
        None
    } else {
        let _slot = VALIDATIONS.try_acquire().map_err(|_| {
            Error::Unavailable("Too many feeds are being validated, try again shortly".to_string())
        })?;
        Some(
            match crate::utils::feed_validation::validate_feed_url(&params.url).await {
                Ok(info) => ValidateResult {
                    valid: true,
                    title: info.title,
                    feed_type: info.feed_type,
                    entry_count: info.entry_count,
                    sample_entries: info.sample_entries,
                    error: String::new(),
                },
                Err(e) => ValidateResult {
                    valid: false,
                    title: String::new(),
                    feed_type: String::new(),
                    entry_count: 0,
                    sample_entries: vec![],
                    error: e.to_string(),
                },
            },
        )
    };

    let template = ValidateTemplate {
        url: params.url,
        result,
    };

    Ok(Html(template.render().map_err(|e| {
        Error::Internal(format!("Template render failed: {e}"))
    })?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe_titled(title: &str) -> RecipeData {
        RecipeData {
            id: 1,
            title: title.to_string(),
            summary: String::new(),
            parsed_sections: None,
            ingredients: vec![],
            cookware: vec![],
            tags: vec![],
            servings: String::new(),
            total_time_minutes: String::new(),
            active_time_minutes: String::new(),
            difficulty: String::new(),
            image_url: String::new(),
            source_url: String::new(),
            feed: FeedData {
                id: 1,
                title: "Test Feed".to_string(),
                author: String::new(),
            },
            metadata: None,
            locale: String::new(),
            locale_name: String::new(),
            locale_detected: false,
        }
    }

    #[tokio::test]
    async fn cards_of_recipes_stored_before_the_limits_are_limited() {
        let pool = db::init_pool("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        sqlx::query("INSERT INTO feeds (id, url) VALUES (1, 'https://example.com/feed')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO recipes (feed_id, external_id, title, enclosure_url, summary, image_url)
             VALUES (1, 'a', ?, 'https://example.com/a.cook', ?, ?)",
        )
        .bind("t".repeat(1_000_000))
        .bind("s".repeat(1_000_000))
        .bind(format!("data:image/png;base64,{}", "A".repeat(1_000_000)))
        .execute(&pool)
        .await
        .unwrap();

        let recipes = db::recipes::list_all_recipes(&pool, 10, 0).await.unwrap();
        let card = &recipe_cards(recipes, HashMap::new())[0];
        assert_eq!(card.title.chars().count(), limits::MAX_TITLE_CHARS);
        assert_eq!(card.summary.chars().count(), limits::MAX_SUMMARY_CHARS);
        assert_eq!(card.image_url, "");
    }

    /// The text between the JSON-LD `<script>` tag and the first `</script`,
    /// which is where an HTML parser ends the element.
    fn json_ld_block(html: &str) -> &str {
        let open = "<script type=\"application/ld+json\">";
        let start = html.find(open).expect("page has a JSON-LD block") + open.len();
        let len = html[start..]
            .to_ascii_lowercase()
            .find("</script")
            .expect("JSON-LD block is closed");
        &html[start..start + len]
    }

    #[test]
    fn recipe_title_cannot_close_the_json_ld_script_block() {
        let payload =
            "</script><script>document.documentElement.setAttribute('data-xss','1')</script>";

        let html = render_recipe_page(
            recipe_titled(payload),
            "https://example.test/recipes/1".to_string(),
        )
        .unwrap();

        // If the title had ended the block early, what is left would not be
        // the complete JSON document.
        let schema: serde_json::Value = serde_json::from_str(json_ld_block(&html))
            .expect("JSON-LD block holds the whole schema document");
        assert_eq!(schema["name"], payload);
        assert!(
            !html.contains("<script>document.documentElement"),
            "the title must not appear as markup anywhere on the page"
        );
    }

    #[test]
    fn nutrition_in_the_schema_is_also_shown_on_the_page() {
        let mut recipe = recipe_titled("Soup");
        recipe.metadata = parse_recipe_for_view(
            "---\nservings: 2\nnutrition:\n  kcal: 326\n  saturated fat: 4 g\n---\nBoil.\n",
        )
        .unwrap()
        .metadata;

        let html =
            render_recipe_page(recipe, "https://example.test/recipes/1".to_string()).unwrap();

        assert!(json_ld_block(&html).contains("\"saturatedFatContent\": \"4 g\""));
        assert!(html.contains("326 calories, 4 g saturated fat"), "{html}");
    }

    #[test]
    fn step_links_in_the_schema_lead_to_steps_on_the_page() {
        let mut recipe = recipe_titled("Soup");
        recipe.parsed_sections = Some(
            parse_recipe_for_view("Chop.\n\n== Broth ==\n\nBoil.\n\nServe.\n")
                .unwrap()
                .sections,
        );

        let page = "https://example.test/recipes/1";
        let html = render_recipe_page(recipe, page.to_string()).unwrap();

        let anchors: Vec<&str> = json_ld_block(&html)
            .split(&format!("{page}#"))
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(anchors, ["step-1-1", "step-2-1", "step-2-2"]);
        for anchor in anchors {
            assert!(html.contains(&format!("id=\"{anchor}\"")), "{anchor}");
        }
    }

    #[test]
    fn recipe_source_link_is_only_rendered_for_http_urls() {
        let mut recipe = recipe_titled("Soup");
        recipe.source_url = "javascript:alert(document.domain)".to_string();

        let html =
            render_recipe_page(recipe, "https://example.test/recipes/1".to_string()).unwrap();

        assert!(!html.contains("href=\"javascript:"));
    }

    #[test]
    fn recipe_source_link_is_rendered_for_https_urls() {
        let mut recipe = recipe_titled("Soup");
        recipe.source_url = "https://example.com/soup".to_string();

        let html =
            render_recipe_page(recipe, "https://example.test/recipes/1".to_string()).unwrap();

        assert!(html.contains("href=\"https://example.com/soup\""));
    }
}
