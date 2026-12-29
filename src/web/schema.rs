//! Schema.org JSON-LD generation for recipes
//! Ported from CookCLI's cooklang_to_schema.rs

use super::handlers::{IngredientData, RecipeData};
use crate::indexer::cooklang_parser::{RecipeSection, StepItem};
use crate::utils::limits;
use serde_json::{json, Value};

/// Minutes in a time as recipes write it: `30`, `45 min`, `1h30m`,
/// `1 hr and 30 min`, `2.25 hours`. A range counts as its start. `None` when
/// any part is not understood, rather than a wrong time.
fn parse_minutes(text: &str) -> Option<u32> {
    let text = text.to_lowercase().replace(['–', '—'], "-");
    let mut rest = text.trim();
    let mut total = 0.0;
    let mut found = false;

    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if number_len == 0 {
            // Only words that join the parts
            let word_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            if !matches!(&rest[..word_len], "and" | "&" | "+" | "," | "about" | "~") {
                return None;
            }
            rest = rest[word_len..].trim_start();
            continue;
        }

        let number: f64 = rest[..number_len].parse().ok()?;
        rest = rest[number_len..].trim_start();
        // The end of a range
        if let Some(end) = rest.strip_prefix('-') {
            let end = end.trim_start();
            let end_len = end
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(end.len());
            end[..end_len].parse::<f64>().ok()?;
            rest = end[end_len..].trim_start();
        }

        let unit_len = rest
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(rest.len());
        let minutes_per_unit = match &rest[..unit_len] {
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0 / 60.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 1.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 60.0,
            "d" | "day" | "days" => 24.0 * 60.0,
            // A number alone is in minutes
            "" if rest.is_empty() && !found => 1.0,
            _ => return None,
        };
        total += number * minutes_per_unit;
        found = true;
        rest = rest[unit_len..].trim_start_matches(['.', ',']).trim_start();
    }

    // The bound keeps the cast exact; no recipe takes a year.
    (found && total < 525_600.0).then(|| total.round() as u32)
}

/// A time as an ISO 8601 duration: `1 hour 30 minutes` is `PT1H30M`. `None` for
/// no time at all and for what [`parse_minutes`] does not understand.
fn format_iso_duration(text: &str) -> Option<String> {
    let minutes = parse_minutes(text).filter(|&minutes| minutes > 0)?;
    Some(match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("PT{minutes}M"),
        (hours, 0) => format!("PT{hours}H"),
        (hours, minutes) => format!("PT{hours}H{minutes}M"),
    })
}

/// `recipeYield`: the bare number of servings, which is what search engines
/// ask for, or the text as written for any other yield (`12 rolls`, `2-4`).
fn recipe_yield(servings: &str) -> Option<String> {
    let servings = servings.trim();
    let digits = servings
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(servings.len());
    let (number, unit) = servings.split_at(digits);
    let counts_servings = matches!(
        unit.trim().to_lowercase().as_str(),
        "" | "serving" | "servings" | "serving(s)" | "portion" | "portions" | "person" | "people"
    );
    if !number.is_empty() && counts_servings {
        return number
            .parse::<u32>()
            .ok()
            .filter(|&count| count > 0)
            .map(|count| count.to_string());
    }
    (!servings.is_empty()).then(|| servings.to_string())
}

/// `url` with everything encoded that a URL may not contain. Stored URLs of
/// GitHub files have the spaces of the file name. `None` if it is no web URL.
fn encoded_url(url: &str) -> Option<String> {
    let url = url::Url::parse(limits::web_url(url)?).ok()?;
    Some(url.to_string())
}

/// Convert RecipeData to Schema.org Recipe JSON-LD. `page_url` is the canonical
/// address of the recipe's page.
///
/// Only what the recipe says goes in: search engines want the image to show the
/// dish, so a recipe without one has no `image`.
pub fn recipe_to_schema_json(recipe: &RecipeData, page_url: &str) -> Value {
    let metadata = recipe.metadata.as_ref();
    // The metadata's value, or else the stored one unless that is empty
    let prefer = |declared: Option<&String>, stored: &String| {
        declared
            .or(Some(stored))
            .filter(|text| !text.trim().is_empty())
            .cloned()
    };

    let mut schema = json!({
        "@context": "https://schema.org",
        "@type": "Recipe",
        "url": page_url
    });
    let mut set = |property: &str, value: Option<Value>| {
        if let Some(value) = value {
            schema[property] = value;
        }
    };

    set(
        "name",
        prefer(metadata.and_then(|m| m.title.as_ref()), &recipe.title).map(Value::from),
    );
    set(
        "description",
        prefer(
            metadata.and_then(|m| m.description.as_ref()),
            &recipe.summary,
        )
        .map(Value::from),
    );
    set("image", encoded_url(&recipe.image_url).map(Value::from));
    set(
        "author",
        prefer(
            metadata.and_then(|m| m.author.as_ref()),
            &recipe.feed.author,
        )
        .map(|name| json!({ "@type": "Person", "name": name })),
    );
    // The file this page is made from
    set(
        "isBasedOn",
        encoded_url(&recipe.source_url).map(Value::from),
    );
    set(
        "inLanguage",
        (!recipe.locale.is_empty()).then(|| json!(recipe.locale)),
    );

    let tags = metadata
        .map(|m| &m.tags)
        .filter(|tags| !tags.is_empty())
        .unwrap_or(&recipe.tags);
    set(
        "keywords",
        (!tags.is_empty()).then(|| json!(tags.join(", "))),
    );

    let servings = prefer(metadata.and_then(|m| m.servings.as_ref()), &recipe.servings)
        .and_then(|servings| recipe_yield(&servings));
    // Nutrition values are per serving, so they need the number of servings.
    let nutrition = metadata
        .map(|m| &m.nutrition)
        .filter(|values| !values.is_empty() && servings.is_some())
        .map(|values| {
            let mut nutrition = json!({ "@type": "NutritionInformation" });
            for (property, amount) in values {
                nutrition[property] = json!(amount);
            }
            nutrition
        });
    set("recipeYield", servings.map(Value::from));
    set("nutrition", nutrition);

    let duration = |time: Option<&String>| format_iso_duration(time?);
    set(
        "prepTime",
        duration(metadata.and_then(|m| m.prep_time.as_ref())).map(Value::from),
    );
    set(
        "cookTime",
        duration(metadata.and_then(|m| m.cook_time.as_ref())).map(Value::from),
    );
    set(
        "totalTime",
        duration(metadata.and_then(|m| m.time.as_ref()))
            .or_else(|| format_iso_duration(&recipe.total_time_minutes))
            .map(Value::from),
    );
    set(
        "recipeCategory",
        metadata.and_then(|m| m.course.as_ref()).map(|c| json!(c)),
    );
    set(
        "recipeCuisine",
        metadata.and_then(|m| m.cuisine.as_ref()).map(|c| json!(c)),
    );

    let ingredients = create_ingredients_list(&recipe.ingredients);
    set(
        "recipeIngredient",
        (!ingredients.is_empty()).then(|| json!(ingredients)),
    );
    let instructions = recipe
        .parsed_sections
        .as_ref()
        .map(|sections| create_instructions_list(sections, page_url))
        .unwrap_or_default();
    set(
        "recipeInstructions",
        (!instructions.is_empty()).then(|| json!(instructions)),
    );

    schema
}

fn create_ingredients_list(ingredients: &[IngredientData]) -> Vec<String> {
    ingredients
        .iter()
        .map(|i| {
            [&i.quantity, &i.unit, &i.name]
                .into_iter()
                .filter(|part| !part.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|text| !text.is_empty())
        .collect()
}

/// The steps, those of a named section grouped under its name. A section
/// without one has its steps directly in the list: `HowToSection` needs a name.
///
/// Steps get no `name`: it should summarise the step, and `Step 1` does not.
/// Their `url` is the anchor `recipe.html` gives them.
fn create_instructions_list(sections: &[RecipeSection], page_url: &str) -> Vec<Value> {
    let mut instructions = Vec::new();
    for (section_index, section) in sections.iter().enumerate() {
        let steps = section
            .steps
            .iter()
            .enumerate()
            .filter_map(|(step_index, step)| {
                let text = step_to_text(step);
                (!text.is_empty()).then(|| {
                    json!({
                        "@type": "HowToStep",
                        "text": text,
                        "url": format!("{page_url}#step-{}-{}", section_index + 1, step_index + 1)
                    })
                })
            });

        match section.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => {
                let steps: Vec<Value> = steps.collect();
                if !steps.is_empty() {
                    instructions.push(json!({
                        "@type": "HowToSection",
                        "name": name,
                        "itemListElement": steps
                    }));
                }
            }
            _ => instructions.extend(steps),
        }
    }
    instructions
}

fn step_to_text(step: &crate::indexer::cooklang_parser::StepData) -> String {
    let mut text = String::new();
    for item in &step.items {
        match item {
            StepItem::Text { value } => text.push_str(value),
            StepItem::Ingredient { name, .. } => text.push_str(name),
            StepItem::Cookware { name, .. } => text.push_str(name),
            StepItem::Timer {
                text: timer_text, ..
            } => text.push_str(timer_text),
            StepItem::Quantity { value } => text.push_str(value),
        }
    }
    text.trim().to_string()
}

/// Serialise a JSON-LD document for embedding in a `<script>` element.
///
/// The values come from feeds we do not control, and JSON escaping alone
/// leaves `<` intact, so a title containing `</script>` would end the element
/// and let the rest be parsed as markup. Serialised JSON only ever contains
/// these characters inside string literals, where the `\uXXXX` form means the
/// same thing, so the document a JSON-LD consumer reads is unchanged.
pub fn json_ld_script_content(schema: &Value) -> String {
    let json = serde_json::to_string_pretty(schema).unwrap_or_else(|_| "{}".to_string());

    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::handlers::FeedData;
    use super::*;
    use crate::indexer::cooklang_parser::parse_recipe;

    const PAGE: &str = "https://example.test/recipes/1";

    /// The schema of a recipe page made from `content`.
    fn schema_of(content: &str) -> Value {
        let parsed = parse_recipe(content).unwrap();
        let mut recipe = sample_recipe_data();
        recipe.metadata = parsed.metadata;
        recipe.parsed_sections = Some(parsed.sections);
        recipe_to_schema_json(&recipe, PAGE)
    }

    /// Minimal RecipeData for schema tests; only fields relevant to the test are varied.
    fn sample_recipe_data() -> RecipeData {
        RecipeData {
            id: 1,
            title: "Test Recipe".to_string(),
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

    #[test]
    fn test_schema_includes_in_language_when_locale_present() {
        let mut recipe = sample_recipe_data();
        recipe.locale = "de".to_string();

        let schema = recipe_to_schema_json(&recipe, PAGE);

        assert_eq!(schema["inLanguage"], json!("de"));
    }

    #[test]
    fn test_schema_omits_in_language_when_locale_absent() {
        let recipe = sample_recipe_data();

        let schema = recipe_to_schema_json(&recipe, PAGE);

        assert!(schema.get("inLanguage").is_none());
    }

    #[test]
    fn test_format_iso_duration() {
        assert_eq!(format_iso_duration("30 minutes"), Some("PT30M".to_string()));
        assert_eq!(format_iso_duration("1 hour"), Some("PT1H".to_string()));
        assert_eq!(
            format_iso_duration("1 hour 30 minutes"),
            Some("PT1H30M".to_string())
        );
        assert_eq!(format_iso_duration("45 min"), Some("PT45M".to_string()));
        assert_eq!(format_iso_duration("15"), Some("PT15M".to_string()));
    }

    #[test]
    fn durations_are_right_or_left_out() {
        for (text, expected) in [
            ("1 hr 30 min", Some("PT1H30M")),
            ("1 hour and 30 minutes", Some("PT1H30M")),
            ("1h30m", Some("PT1H30M")),
            ("2.25 hours", Some("PT2H15M")),
            ("10-15 min", Some("PT10M")),
            ("10 – 15 min.", Some("PT10M")),
            ("90", Some("PT1H30M")),
            ("2 days", Some("PT48H")),
            ("0 minutes", None),
            ("0S", None),
            ("3 weeks", None),
            ("1 1/2 hours", None),
            ("1 hour, overnight", None),
            ("a while", None),
            ("1 hour 30", None),
            ("99999999999999999999 days", None),
            ("", None),
        ] {
            assert_eq!(format_iso_duration(text).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn the_yield_is_a_bare_number_only_for_servings() {
        for (text, expected) in [
            ("4", Some("4")),
            ("4 servings", Some("4")),
            ("4 serving(s)", Some("4")),
            ("6 people", Some("6")),
            ("12 rolls", Some("12 rolls")),
            ("2-4", Some("2-4")),
            ("0", None),
            (" ", None),
        ] {
            assert_eq!(recipe_yield(text).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn urls_are_encoded_and_the_page_is_the_url_of_the_recipe() {
        let mut recipe = sample_recipe_data();
        recipe.image_url = "https://example.com/Feta Eggs.jpg".to_string();
        recipe.source_url = "https://example.com/Käse %231.cook".to_string();

        let schema = recipe_to_schema_json(&recipe, PAGE);

        assert_eq!(schema["image"], "https://example.com/Feta%20Eggs.jpg");
        assert_eq!(schema["url"], PAGE);
        assert_eq!(
            schema["isBasedOn"],
            "https://example.com/K%C3%A4se%20%231.cook"
        );
    }

    #[test]
    fn a_recipe_without_an_image_claims_none() {
        let schema = recipe_to_schema_json(&sample_recipe_data(), PAGE);
        assert!(schema.get("image").is_none());
    }

    #[test]
    fn stored_tags_stand_in_when_the_metadata_has_none() {
        let mut recipe = sample_recipe_data();
        recipe.metadata = parse_recipe("---\ntitle: Soup\n---\nBoil.\n")
            .unwrap()
            .metadata;
        recipe.tags = vec!["soup".to_string(), "quick".to_string()];
        assert_eq!(
            recipe_to_schema_json(&recipe, PAGE)["keywords"],
            "soup, quick"
        );
    }

    #[test]
    fn nutrition_comes_with_the_servings_it_is_for() {
        let nutrition = "nutrition:\n  calories: 326 kcal\n  protein: 15 g";
        let schema = schema_of(&format!("---\nservings: 4\n{nutrition}\n---\nBoil.\n"));
        assert_eq!(
            schema["nutrition"],
            json!({
                "@type": "NutritionInformation",
                "calories": "326 calories",
                "proteinContent": "15 g"
            })
        );

        let schema = schema_of(&format!("---\n{nutrition}\n---\nBoil.\n"));
        assert!(schema.get("nutrition").is_none());
    }

    #[test]
    fn steps_link_to_the_page_and_only_named_sections_group_them() {
        let schema = schema_of("Chop @leek{}.\n\n== Broth ==\n\nBoil @water{}.\n\nServe.\n");
        assert_eq!(
            schema["recipeInstructions"],
            json!([
                { "@type": "HowToStep", "text": "Chop leek.", "url": format!("{PAGE}#step-1-1") },
                { "@type": "HowToSection", "name": "Broth", "itemListElement": [
                    { "@type": "HowToStep", "text": "Boil water.", "url": format!("{PAGE}#step-2-1") },
                    { "@type": "HowToStep", "text": "Serve.", "url": format!("{PAGE}#step-2-2") },
                ]},
            ])
        );
    }

    #[test]
    fn json_ld_script_content_has_no_html_significant_characters() {
        let schema = json!({ "name": "</script><!--<script>&amp; a\u{2028}b\u{2029}c" });

        let out = json_ld_script_content(&schema);

        for forbidden in ['<', '>', '&', '\u{2028}', '\u{2029}'] {
            assert!(!out.contains(forbidden), "{forbidden:?} left in {out}");
        }
    }

    #[test]
    fn json_ld_script_content_round_trips_to_the_same_document() {
        let schema = json!({
            "name": "</script><!--<script>&amp; a\u{2028}b\u{2029}c",
            "recipeIngredient": ["1 < 2", "salt & pepper"]
        });

        let parsed: Value = serde_json::from_str(&json_ld_script_content(&schema)).unwrap();

        assert_eq!(parsed, schema);
    }
}
