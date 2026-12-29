// Cooklang parser integration for recipe parsing and structured data extraction
use anyhow::{Context, Result};
use cooklang::analysis::{CheckOptions, CheckResult};
use cooklang::metadata::{CooklangValueExt, Metadata, RecipeTime, StdKey};
use cooklang::nutrition::NutritionValue;
use cooklang::{Content, Converter, CooklangParser, Extensions, Item, ParseOptions};
use serde::{Deserialize, Serialize};
use serde_yaml::Value as YamlValue;

use crate::db::tags::cap_tags;
use crate::indexer::parse_limits;
use crate::indexer::recipe_facts::RecipeFacts;
use tracing::{debug, warn};

/// Parsed recipe structure for JSON storage
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRecipeData {
    pub sections: Vec<RecipeSection>,
    pub ingredients: Vec<IngredientData>,
    pub cookware: Vec<CookwareData>,
    pub timers: Vec<TimerData>,
    pub metadata: Option<RecipeMetadata>,
    /// Servings, total time and difficulty, read with the cooklang crate's
    /// metadata helpers. Empty when the recipe declares none.
    #[serde(default)]
    pub facts: RecipeFacts,
}

impl ParsedRecipeData {
    /// The recipe's ingredients as rows for the `recipe_ingredients` table.
    pub fn ingredient_rows(&self) -> Vec<crate::db::models::RecipeIngredient> {
        self.ingredients
            .iter()
            .map(|ingredient| crate::db::models::RecipeIngredient {
                name: ingredient.name.clone(),
                quantity: ingredient.quantity_value,
                unit: ingredient.unit.clone(),
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeMetadata {
    pub tags: Vec<String>,
    pub title: Option<String>,
    pub locale: Option<String>,
    pub description: Option<String>,
    pub servings: Option<String>,
    pub time: Option<String>,
    pub difficulty: Option<String>,
    pub course: Option<String>,
    pub prep_time: Option<String>,
    pub cook_time: Option<String>,
    pub cuisine: Option<String>,
    pub diet: Option<String>,
    pub author: Option<String>,
    pub source: Option<String>,
    pub image: Option<String>,
    /// Nutrition values per serving: schema.org property and amount with unit.
    #[serde(default)]
    pub nutrition: Vec<(String, String)>,
    pub custom: Vec<(String, String)>,
}

impl RecipeMetadata {
    /// The nutrition values for readers: `326 calories, 4 g saturated fat`.
    /// `None` without any.
    pub fn nutrition_text(&self) -> Option<String> {
        let values: Vec<String> = self
            .nutrition
            .iter()
            .map(|(property, amount)| {
                if property == "calories" {
                    return amount.clone();
                }
                // `saturatedFatContent` is `saturated fat`
                let mut text = format!("{amount} ");
                for c in property.trim_end_matches("Content").chars() {
                    if c.is_ascii_uppercase() {
                        text.push(' ');
                    }
                    text.push(c.to_ascii_lowercase());
                }
                text
            })
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeSection {
    pub name: Option<String>,
    pub steps: Vec<StepData>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepData {
    pub items: Vec<StepItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StepItem {
    Text { value: String },
    Ingredient { index: usize, name: String },
    Cookware { index: usize, name: String },
    Timer { index: usize, text: String },
    Quantity { value: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngredientData {
    pub name: String,
    pub quantity: Option<String>,
    pub quantity_value: Option<f64>, // Raw numeric value for database
    pub unit: Option<String>,
    pub is_reference: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookwareData {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimerData {
    pub quantity: Option<String>,
    pub unit: Option<String>,
}

/// Format a cooklang quantity value to string
fn format_quantity(value: &cooklang::Value) -> Option<String> {
    match value {
        cooklang::Value::Number(num) => {
            let val = num.value();
            // Handle common fractions
            let frac_val = (val * 4.0).round() / 4.0; // Round to nearest 1/4
            let diff = (val - frac_val).abs();

            if diff < 0.01 {
                let whole = frac_val.floor() as i32;
                let frac = frac_val - whole as f64;

                if frac < 0.01 {
                    return Some(whole.to_string());
                }

                let frac_str = if (frac - 0.25).abs() < 0.01 {
                    "¼"
                } else if (frac - 0.5).abs() < 0.01 {
                    "½"
                } else if (frac - 0.75).abs() < 0.01 {
                    "¾"
                } else {
                    return Some(format!("{val:.2}"));
                };

                if whole > 0 {
                    Some(format!("{whole} {frac_str}"))
                } else {
                    Some(frac_str.to_string())
                }
            } else {
                Some(
                    format!("{val:.2}")
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_string(),
                )
            }
        }
        cooklang::Value::Range { start, end } => {
            let start_val = cooklang::Value::Number(*start);
            let end_val = cooklang::Value::Number(*end);
            let start_str = format_quantity(&start_val)?;
            let end_str = format_quantity(&end_val)?;
            Some(format!("{start_str}-{end_str}"))
        }
        cooklang::Value::Text(t) => Some(t.to_string()),
    }
}

/// The tags in a `tags` metadata value (a comma separated string, or a list of
/// strings and numbers), limited by [`cap_tags`]. `None` if it is neither.
///
/// Use this instead of cooklang's `Metadata::tags`, which compares every tag
/// with every other one, so a long enough list blocks the thread.
fn capped_tags(value: &YamlValue) -> Option<Vec<String>> {
    if let Some(list) = value.as_str() {
        let tags = list.split(',').map(str::trim);
        return Some(cap_tags(tags.filter(|tag| !tag.is_empty())));
    }
    let tags = value.as_string_list(",")?;
    Some(cap_tags(tags.iter().filter(|tag| !tag.is_empty())))
}

/// Parse options that keep cooklang from running `Metadata::tags`' comparison
/// (see [`capped_tags`]) as its check of the `tags` key. A value that is not a
/// tag list still goes through that check, which rejects it with a warning
/// before comparing anything.
fn parse_options() -> ParseOptions<'static> {
    ParseOptions {
        metadata_validator: Some(Box::new(
            |key: &YamlValue, value: &YamlValue, options: &mut CheckOptions| {
                // Parsed rather than compared: `tag` is an alias of `tags`.
                if let Some(Ok(StdKey::Tags)) = key.as_str().map(str::parse) {
                    options.run_std_checks(capped_tags(value).is_none());
                }
                CheckResult::Ok
            },
        )),
        ..ParseOptions::default()
    }
}

/// How many parser warnings a log line quotes, and how much of each.
/// Both the number of warnings and the text in them come from the recipe.
const LOGGED_WARNINGS: usize = 3;
const LOGGED_WARNING_CHARS: usize = 120;

/// One bounded line for any number of parser warnings: the total and the first
/// few messages, shortened.
fn summarize_warnings<T: std::fmt::Display>(warnings: impl Iterator<Item = T>) -> Option<String> {
    let mut count = 0;
    let mut quoted = Vec::new();
    for warning in warnings {
        count += 1;
        if quoted.len() < LOGGED_WARNINGS {
            let message = warning.to_string();
            quoted.push(format!("{message:.LOGGED_WARNING_CHARS$}"));
        }
    }
    (count > 0).then(|| format!("{count} in total, first: {}", quoted.join("; ")))
}

/// `text` without surrounding whitespace, unless nothing is left.
fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The text of a standard key; the elements of a list are joined.
fn text_of(meta: &Metadata, key: StdKey) -> Option<String> {
    let value = meta.get(key)?;
    match value.as_sequence() {
        Some(list) => {
            let parts: Vec<_> = list.iter().filter_map(|v| v.as_str_like()).collect();
            non_empty(&parts.join(", "))
        }
        None => non_empty(&value.as_str_like()?),
    }
}

/// The recipe's author; when none is named, the author of its source, also from
/// `source: {name: ..., author: ...}`, which the cooklang crate does not read.
fn author(meta: &Metadata) -> Option<String> {
    match meta.author() {
        Some(author) => author.name().and_then(non_empty),
        None => non_empty(&meta.get(StdKey::Source)?.get("author")?.as_str_like()?),
    }
}

/// The `nutrition:` amounts that schema.org has a property for.
fn nutrition(meta: &Metadata) -> Vec<(String, String)> {
    let mut values: Vec<(String, String)> = Vec::new();
    for entry in meta.nutrition().unwrap_or_default() {
        let (Some(nutrient), NutritionValue::Amount { amount, unit }) =
            (entry.nutrient, &entry.value)
        else {
            continue;
        };
        // `salt` shares the property of sodium, but is another amount.
        if nutrient.schema.is_empty()
            || nutrient.name == "salt"
            || values
                .iter()
                .any(|(property, _)| property == nutrient.schema)
        {
            continue;
        }
        let amount = nutrient.format_amount(*amount);
        let amount = match amount.split_once('.') {
            Some((whole, decimals)) if decimals.bytes().all(|b| b == b'0') => whole,
            _ => &amount,
        };
        let unit = if nutrient.energy { "calories" } else { unit };
        values.push((nutrient.schema.to_string(), format!("{amount} {unit}")));
    }
    values
}

/// The key with the total time, when it is not one of the standard names.
fn total_time_key(meta: &Metadata) -> Option<&'static str> {
    if meta.get(StdKey::Time).is_some() {
        return None;
    }
    ["total time", "total_time"]
        .into_iter()
        .find(|key| meta.get(*key).is_some())
}

/// Total, preparation and cooking time for display. A time that cooklang cannot
/// read (`1 hr 30 min`) is kept as written.
fn times(meta: &Metadata) -> (Option<String>, Option<String>, Option<String>) {
    let converter = Converter::default();
    let in_minutes = |minutes: u32| format!("{minutes} minutes");
    let single = |value: &YamlValue| match value.as_minutes(&converter) {
        Some(minutes) => Some(in_minutes(minutes)),
        None => non_empty(&value.as_str_like()?),
    };

    let mut total = total_time_key(meta)
        .and_then(|key| meta.get(key))
        .and_then(single);
    let mut prep = meta.get(StdKey::PrepTime).and_then(single);
    let mut cook = meta.get(StdKey::CookTime).and_then(single);
    if let Some(time) = meta.get(StdKey::Time) {
        match time.as_time(&converter) {
            // `time: {prep: ..., cook: ...}`
            Some(RecipeTime::Composed {
                prep_time,
                cook_time,
            }) => {
                prep = prep.or(prep_time.map(in_minutes));
                cook = cook.or(cook_time.map(in_minutes));
            }
            Some(RecipeTime::Total(minutes)) => total = Some(in_minutes(minutes)),
            None => total = single(time),
        }
    }
    (total, prep, cook)
}

/// Parse a Cooklang recipe string into structured data
pub fn parse_recipe(content: &str) -> Result<ParsedRecipeData> {
    parse(content, true)
}

/// [`parse_recipe`] without logging the parser's warnings, for page views:
/// those parse the same recipe again on every request.
pub fn parse_recipe_for_view(content: &str) -> Result<ParsedRecipeData> {
    parse(content, false)
}

fn parse(content: &str, log_warnings: bool) -> Result<ParsedRecipeData> {
    debug!("Parsing Cooklang recipe with cooklang library");

    if let Err(refusal) = parse_limits::check(content) {
        if log_warnings {
            warn!("Recipe not parsed: {}", refusal);
        }
        return Err(refusal);
    }

    // Create parser with basic extensions
    let parser = CooklangParser::new(Extensions::empty(), Converter::default());

    // Parse the recipe
    let parsed = parser.parse_with_options(content, parse_options());

    // Log warnings if any
    if log_warnings {
        if let Some(summary) = summarize_warnings(parsed.report().warnings()) {
            warn!("Recipe parsing warnings: {}", summary);
        }
    }

    // Extract result
    let (recipe, _warnings) = parsed
        .into_result()
        .context("Failed to parse recipe with cooklang parser")?;

    // Extract metadata
    let meta = &recipe.metadata;
    let facts = RecipeFacts::from_metadata(meta, &Converter::default());
    let tags = meta
        .get(StdKey::Tags)
        .and_then(capped_tags)
        .unwrap_or_default();

    // Normalized `lang` / `lang-REGION` if cooklang could parse the declared locale.
    // Cooklang rejects anything that isn't its strict format (e.g. `de`, `en_US`).
    // Reuses the same canonicalization `SearchIndex::search` applies to incoming
    // filters, so the two can't drift on what "canonical" means.
    let declared_locale = meta.locale().map(|(lang, region)| {
        let code = match region {
            Some(region) => format!("{lang}-{region}"),
            None => lang.to_string(),
        };
        crate::indexer::locale::normalize_code(&code)
    });

    let mut custom = Vec::new();
    for (key, value) in &meta.map {
        // Only drop the raw `locale` key when we actually captured it as a typed
        // locale; otherwise an unparseable value would vanish entirely, so let it
        // fall through to `custom`.
        let shown_elsewhere = match key.as_str() {
            Some("locale") => declared_locale.is_some(),
            Some(name) => {
                // The value of a standard key, under whichever of its names
                // it was read from.
                name.parse::<StdKey>()
                    .is_ok_and(|std| meta.get(std).is_some_and(|read| std::ptr::eq(read, value)))
                    || total_time_key(meta) == Some(name)
            }
            None => false,
        };
        if !shown_elsewhere {
            if let (Some(k), Some(v)) = (key.as_str(), value.as_str()) {
                custom.push((k.to_string(), v.to_string()));
            }
        }
    }

    let metadata = if tags.is_empty() && meta.map.is_empty() {
        None
    } else {
        let (time_str, prep_str, cook_str) = times(meta);

        Some(RecipeMetadata {
            tags,
            title: meta.title().map(|t| t.to_string()),
            locale: declared_locale,
            description: meta.description().map(|d| d.to_string()),
            servings: meta.servings().map(|s| format!("{s}")),
            time: time_str,
            difficulty: text_of(meta, StdKey::Difficulty),
            course: text_of(meta, StdKey::Course),
            prep_time: prep_str,
            cook_time: cook_str,
            cuisine: text_of(meta, StdKey::Cuisine),
            diet: text_of(meta, StdKey::Diet),
            author: author(meta),
            source: meta
                .get(StdKey::Source)
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            image: meta.get(StdKey::Images).and_then(|images| {
                // `images` can list several: the first one is the recipe's.
                let first = match images.as_sequence() {
                    Some(list) => list.first()?,
                    None => images,
                };
                non_empty(first.as_str()?)
            }),
            nutrition: nutrition(meta),
            custom,
        })
    };

    // Extract ingredients
    let mut ingredients = Vec::new();
    for ingredient in &recipe.ingredients {
        let quantity_value = ingredient.quantity.as_ref().and_then(|q| {
            match q.value() {
                cooklang::Value::Number(num) => Some(num.value()),
                cooklang::Value::Range { start, .. } => Some(start.value()), // Use start of range
                _ => None,
            }
        });

        ingredients.push(IngredientData {
            name: ingredient.name.to_string(),
            quantity: ingredient
                .quantity
                .as_ref()
                .and_then(|q| format_quantity(q.value())),
            quantity_value,
            unit: ingredient
                .quantity
                .as_ref()
                .and_then(|q| q.unit().map(|u| u.to_string())),
            is_reference: ingredient.reference.is_some(),
        });
    }

    // Extract cookware
    let mut cookware = Vec::new();
    for item in &recipe.cookware {
        cookware.push(CookwareData {
            name: item.name.to_string(),
        });
    }

    // Extract timers
    let mut timers = Vec::new();
    for timer in &recipe.timers {
        timers.push(TimerData {
            quantity: timer
                .quantity
                .as_ref()
                .and_then(|q| format_quantity(q.value())),
            unit: timer
                .quantity
                .as_ref()
                .and_then(|q| q.unit().map(|u| u.to_string())),
        });
    }

    // Extract sections and steps
    let mut sections = Vec::new();
    for section in &recipe.sections {
        let mut section_steps = Vec::new();
        let mut section_notes = Vec::new();

        for content in &section.content {
            match content {
                Content::Step(step) => {
                    let mut step_items = Vec::new();

                    for item in &step.items {
                        match item {
                            Item::Text { value } => {
                                step_items.push(StepItem::Text {
                                    value: value.to_string(),
                                });
                            }
                            Item::Ingredient { index } => {
                                if let Some(ing) = recipe.ingredients.get(*index) {
                                    step_items.push(StepItem::Ingredient {
                                        index: *index,
                                        name: ing.name.to_string(),
                                    });
                                }
                            }
                            Item::Cookware { index } => {
                                if let Some(cw) = recipe.cookware.get(*index) {
                                    step_items.push(StepItem::Cookware {
                                        index: *index,
                                        name: cw.name.to_string(),
                                    });
                                }
                            }
                            Item::Timer { index } => {
                                if let Some(timer) = recipe.timers.get(*index) {
                                    let mut timer_text = String::new();

                                    if let Some(quantity) = &timer.quantity {
                                        if let Some(formatted) = format_quantity(quantity.value()) {
                                            timer_text.push_str(&formatted);
                                        }
                                        if let Some(unit) = quantity.unit() {
                                            if !timer_text.is_empty() {
                                                timer_text.push(' ');
                                            }
                                            timer_text.push_str(unit);
                                        }
                                    }

                                    if timer_text.is_empty() {
                                        timer_text = "timer".to_string();
                                    }

                                    step_items.push(StepItem::Timer {
                                        index: *index,
                                        text: timer_text,
                                    });
                                }
                            }
                            Item::InlineQuantity { index } => {
                                if let Some(q) = recipe.inline_quantities.get(*index) {
                                    let mut qty = format_quantity(q.value()).unwrap_or_default();
                                    if let Some(unit) = q.unit() {
                                        if !qty.is_empty() {
                                            qty.push_str(&format!(" {unit}"));
                                        } else {
                                            qty = unit.to_string();
                                        }
                                    }
                                    step_items.push(StepItem::Quantity { value: qty });
                                }
                            }
                        }
                    }

                    section_steps.push(StepData { items: step_items });
                }
                Content::Text(text) => {
                    // These are notes (lines starting with --)
                    let text = text.text();
                    let text = text.trim();
                    if text != "-" && !text.is_empty() {
                        section_notes.push(text.to_string());
                    }
                }
            }
        }

        // Only add section if it has steps or notes
        if !section_steps.is_empty() || !section_notes.is_empty() {
            sections.push(RecipeSection {
                name: section.name.clone(),
                steps: section_steps,
                notes: section_notes,
            });
        }
    }

    Ok(ParsedRecipeData {
        sections,
        ingredients,
        cookware,
        timers,
        metadata,
        facts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_recipe() {
        let content = r#"
>> servings: 2

Mix @flour{2%cups} with @water{1%cup}.
Heat in #oven{} for ~{20%minutes}.
"#;

        let result = parse_recipe(content);
        assert!(result.is_ok());

        let parsed = result.unwrap();
        assert_eq!(parsed.ingredients.len(), 2);
        assert_eq!(parsed.cookware.len(), 1);
        assert_eq!(parsed.timers.len(), 1);
        assert!(!parsed.sections.is_empty());
    }

    fn metadata(front_matter: &str) -> RecipeMetadata {
        parse_recipe(&format!("---\n{front_matter}\n---\nStir.\n"))
            .unwrap()
            .metadata
            .expect("metadata should be present")
    }

    #[test]
    fn alternative_key_names_are_read_and_not_repeated_as_custom() {
        let m = metadata(
            "serves: 8\ncategory: Soups\nintroduction: Warming.\npicture: soup.jpg\nprep_time: 5 min\ncook_time: 1h",
        );

        assert_eq!(m.servings.as_deref(), Some("8"));
        assert_eq!(m.course.as_deref(), Some("Soups"));
        assert_eq!(m.description.as_deref(), Some("Warming."));
        assert_eq!(m.image.as_deref(), Some("soup.jpg"));
        assert_eq!(m.prep_time.as_deref(), Some("5 minutes"));
        assert_eq!(m.cook_time.as_deref(), Some("60 minutes"));
        assert_eq!(m.custom, vec![]);
    }

    #[test]
    fn an_alternative_key_next_to_its_main_key_stays_visible() {
        let m = metadata("course: Dinner\ncategory: Soups");

        assert_eq!(m.course.as_deref(), Some("Dinner"));
        assert_eq!(
            m.custom,
            vec![("category".to_string(), "Soups".to_string())]
        );
    }

    #[test]
    fn lists_are_read_where_one_value_is_expected() {
        let m = metadata("course: [dinner, soup]\nimages: [a.jpg, b.jpg]");

        assert_eq!(m.course.as_deref(), Some("dinner, soup"));
        assert_eq!(m.image.as_deref(), Some("a.jpg"));
    }

    #[test]
    fn the_author_of_the_source_is_the_author_unless_one_is_named() {
        let source = "source:\n  name: Meal Plan\n  author: Nisha Vora";
        assert_eq!(metadata(source).author.as_deref(), Some("Nisha Vora"));
        assert_eq!(
            metadata(&format!("author: Ian\n{source}"))
                .author
                .as_deref(),
            Some("Ian")
        );
    }

    #[test]
    fn nutrition_amounts_are_named_by_their_schema_property() {
        let m = metadata(
            "nutrition:\n  calories: 326 kcal\n  fat: 4 g\n  salt: 2 g\n  zinc: 1 mg\n  sugar: a lot",
        );
        assert_eq!(
            m.nutrition,
            vec![
                ("calories".to_string(), "326 calories".to_string()),
                ("fatContent".to_string(), "4 g".to_string()),
            ]
        );
    }

    #[test]
    fn times_are_kept_independently_and_as_written_when_not_understood() {
        let m = metadata("time: 1 hr 30 min\nprep time: 10 min\ncook time: a while");
        assert_eq!(m.time.as_deref(), Some("1 hr 30 min"));
        assert_eq!(m.prep_time.as_deref(), Some("10 minutes"));
        assert_eq!(m.cook_time.as_deref(), Some("a while"));

        let m = metadata("time: 45 min\nprep time: 10 min");
        assert_eq!(m.time.as_deref(), Some("45 minutes"));
        assert_eq!(m.prep_time.as_deref(), Some("10 minutes"));

        let m = metadata("total time: 2h");
        assert_eq!(m.time.as_deref(), Some("120 minutes"));
        assert_eq!(m.custom, vec![]);
    }

    #[test]
    fn test_summarize_warnings_is_bounded() {
        assert_eq!(summarize_warnings(std::iter::empty::<&str>()), None);
        assert_eq!(
            summarize_warnings(["a", "b"].iter()),
            Some("2 in total, first: a; b".to_string())
        );

        // Many warnings, each quoting a huge multi-byte string from the recipe.
        let huge = "é".repeat(100_000);
        let summary = summarize_warnings(std::iter::repeat_n(&huge, 1_000)).unwrap();
        assert!(summary.starts_with("1000 in total, first: é"));
        assert!(summary.chars().count() < (LOGGED_WARNINGS + 1) * LOGGED_WARNING_CHARS);
    }

    #[test]
    fn test_format_quantity_fractions() {
        let half = cooklang::Value::Number(cooklang::quantity::Number::Regular(0.5));
        assert_eq!(format_quantity(&half), Some("½".to_string()));

        let one_and_half = cooklang::Value::Number(cooklang::quantity::Number::Regular(1.5));
        assert_eq!(format_quantity(&one_and_half), Some("1 ½".to_string()));
    }

    #[test]
    fn test_declared_locale_with_region() {
        let content = r#"---
locale: en_US
---

Mix @flour{2%cups} with @water{1%cup}.
"#;

        let parsed = parse_recipe(content).unwrap();
        let metadata = parsed.metadata.expect("metadata should be present");

        assert_eq!(metadata.locale, Some("en-US".to_string()));
        // The locale must not also leak into `custom`.
        assert!(!metadata.custom.iter().any(|(k, _)| k == "locale"));
    }

    #[test]
    fn test_declared_locale_without_region() {
        let content = r#"---
locale: de
---

@Mehl{200%g} mit @Wasser{100%ml} verrühren.
"#;

        let parsed = parse_recipe(content).unwrap();
        let metadata = parsed.metadata.expect("metadata should be present");

        assert_eq!(metadata.locale, Some("de".to_string()));
    }

    #[test]
    fn test_unparseable_locale_falls_back_to_custom() {
        // Cooklang only accepts `en_US`; a hyphenated value fails its validation.
        // It must still survive as a custom metadata entry rather than vanishing.
        let content = "---\nlocale: en-US\n---\n\nMix @flour{2%cups} with @water{1%cup}.\n";

        let parsed = parse_recipe(content).unwrap();
        let metadata = parsed.metadata.expect("metadata should be present");

        assert_eq!(metadata.locale, None);
        assert!(metadata
            .custom
            .iter()
            .any(|(k, v)| k == "locale" && v == "en-US"));
    }

    #[test]
    fn tags_are_read_from_a_string_or_a_list() {
        for (content, expected) in [
            (
                "---\ntags: Dessert, quick ,, Dessert\n---\nStir.\n",
                vec!["Dessert", "quick"],
            ),
            (
                "---\ntags: [Dessert, 30, \"\", Dessert]\n---\nStir.\n",
                vec!["Dessert", "30"],
            ),
            (
                ">> tags: Dessert, quick\n\nStir.\n",
                vec!["Dessert", "quick"],
            ),
            ("---\ntags: [Dessert, [quick]]\n---\nStir.\n", vec![]),
            ("---\ntags:\n---\nStir.\n", vec![]),
        ] {
            let metadata = parse_recipe(content).unwrap().metadata.unwrap();
            assert_eq!(metadata.tags, expected, "{content}");
        }
    }

    /// Every way to write a tag list, with about as many tags as fit into the
    /// largest front matter that is parsed.
    #[test]
    fn a_huge_tag_list_is_capped_while_parsing() {
        use crate::db::tags::MAX_TAGS_PER_RECIPE;

        let tags: Vec<String> = (0..14_000).map(|i| format!("t{i}")).collect();
        let list = tags.join(", ");
        let first = &tags[..MAX_TAGS_PER_RECIPE];

        for (content, expected) in [
            (format!("---\ntags: {list}\n---\nStir.\n"), first),
            (format!("---\ntags: [{list}]\n---\nStir.\n"), first),
            (format!(">> tags: {list}\n\nStir.\n"), first),
            // The alternative name is read and checked by cooklang like `tags`.
            (format!("---\ntag: [{list}]\n---\nStir.\n"), first),
            (format!(">> tag: {list}\n\nStir.\n"), first),
        ] {
            let metadata = parse_recipe(&content).unwrap().metadata.unwrap();
            assert_eq!(metadata.tags, expected, "{}", &content[..20]);
        }
    }

    #[test]
    fn test_no_declared_locale() {
        let content = "Mix @flour{2%cups} with @water{1%cup}.\n";

        let parsed = parse_recipe(content).unwrap();

        // No metadata at all, or metadata with no locale — both mean "not declared".
        let locale = parsed.metadata.and_then(|m| m.locale);
        assert_eq!(locale, None);
    }
}
