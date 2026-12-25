//! Limits a recipe has to meet before it is parsed.
//!
//! A `.cook` file comes from a publisher, and it is parsed when it is crawled,
//! when it is indexed and again for every view of its page. Some short texts
//! cost the parsers far more than their size: YAML aliases repeat the value
//! they point to, and unclosed brackets or `@name{` make them scan the rest of
//! the text again for each one. All limits are at least ten times what the
//! largest recipes in the federation need.

use anyhow::{bail, Result};
use serde::de::{DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess};
use serde::de::{VariantAccess, Visitor};
use std::fmt;

/// Largest recipe parsed, in bytes. A larger one can be stored and downloaded.
pub const MAX_RECIPE_BYTES: usize = 256 * 1024;

/// Most lines, each of which can become a step.
const MAX_LINES: usize = 10_000;

/// Most `@`, `#` and `~`, each of which can become an ingredient, a piece of
/// cookware or a timer.
const MAX_COMPONENTS: usize = 5_000;

/// Largest front matter, in bytes.
const MAX_FRONT_MATTER_BYTES: usize = 128 * 1024;

/// Most opening brackets in the front matter times its size. The YAML scanner
/// goes through all brackets still open for every token. Brackets inside quotes
/// count as well: telling them apart takes the scanner itself.
const MAX_BRACKET_COST: usize = 100_000_000;

/// How much a front matter may grow beyond twice its size through aliases, in
/// bytes of text plus one for each value.
const MAX_ALIAS_GROWTH: usize = 100_000;

/// Refuse a recipe that is out of proportion. Takes linear time.
pub fn check(content: &str) -> Result<()> {
    if content.len() > MAX_RECIPE_BYTES {
        bail!("recipe is larger than {MAX_RECIPE_BYTES} bytes");
    }
    if content.bytes().filter(|b| *b == b'\n').count() > MAX_LINES {
        bail!("recipe has more than {MAX_LINES} lines");
    }
    let is_marker = |b: &u8| matches!(b, b'@' | b'#' | b'~');
    if content.bytes().filter(is_marker).count() > MAX_COMPONENTS {
        bail!("recipe has more than {MAX_COMPONENTS} ingredients, cookware and timers");
    }
    match front_matter(content) {
        Some(yaml) => check_front_matter(yaml),
        None => Ok(()),
    }
}

/// The text cooklang takes for front matter: whatever is between the first two
/// lines that are `---`.
fn front_matter(content: &str) -> Option<&str> {
    let mut offset = 0;
    let mut fences = content.split_inclusive('\n').filter_map(|line| {
        let start = offset;
        offset += line.len();
        (line.trim_end() == "---").then_some((start, offset))
    });
    let (_, start) = fences.next()?;
    let (end, _) = fences.next()?;
    Some(&content[start..end])
}

fn check_front_matter(yaml: &str) -> Result<()> {
    if yaml.len() > MAX_FRONT_MATTER_BYTES {
        bail!("front matter is larger than {MAX_FRONT_MATTER_BYTES} bytes");
    }
    let brackets = yaml.bytes().filter(|b| matches!(b, b'[' | b'{')).count();
    if brackets.saturating_mul(yaml.len()) > MAX_BRACKET_COST {
        bail!("front matter has too many brackets");
    }

    let mut budget = Budget {
        left: yaml.len() * 2 + MAX_ALIAS_GROWTH,
        exceeded: false,
    };
    // Any other error is for cooklang to report. It reads the same values in
    // the same order, so it does not get further than this did.
    let _ = budget.deserialize(serde_yaml::Deserializer::from_str(yaml));
    if budget.exceeded {
        bail!("front matter repeats too much through aliases");
    }
    Ok(())
}

/// Walks a YAML document as if to load it, aliases followed, but only adds up
/// its size and stops when that passes `left`.
struct Budget {
    left: usize,
    exceeded: bool,
}

impl Budget {
    fn spend<E: Error>(&mut self, bytes: usize) -> Result<(), E> {
        match self.left.checked_sub(bytes + 1) {
            Some(left) => {
                self.left = left;
                Ok(())
            }
            None => {
                self.exceeded = true;
                Err(E::custom("too large"))
            }
        }
    }
}

impl<'de> DeserializeSeed<'de> for &mut Budget {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Budget {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any YAML value")
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_none<E: Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<(), E> {
        self.spend(text.len())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while items.next_element_seed(&mut *self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while entries.next_key_seed(&mut *self)?.is_some() {
            entries.next_value_seed(&mut *self)?;
        }
        Ok(())
    }

    // A tagged value: `!tag value`.
    fn visit_enum<A: EnumAccess<'de>>(self, tagged: A) -> Result<(), A::Error> {
        let (tag, value) = tagged.variant::<String>()?;
        self.spend(tag.len())?;
        value.newtype_variant_seed(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::cooklang_parser::parse_recipe;

    fn refusal(content: &str) -> String {
        parse_recipe(content).unwrap_err().to_string()
    }

    fn with_front_matter(yaml: &str) -> String {
        format!("---\n{yaml}\n---\nStir @salt{{}}.\n")
    }

    #[test]
    fn large_but_plausible_recipes_parse() {
        // Many times the size of any real recipe.
        let steps = "Mix @flour{250%g} and @water{1%l} in a #bowl{} for ~{5%minutes}.\n\n";
        assert!(parse_recipe(&steps.repeat(1_000)).is_ok());

        let tags: Vec<String> = (0..2_000).map(|n| format!("tag{n}")).collect();
        let svg = "<path d='M0 0L9 9' style='a{b:c}'/>".repeat(20) + &"M0 0L9 9".repeat(10_000);
        let parsed = parse_recipe(&with_front_matter(&format!(
            "title: Soup & bread *fresh*\ntags: [{}]\nimage: \"data:image/svg+xml,{svg}\"",
            tags.join(", ")
        )))
        .unwrap();
        assert_eq!(
            parsed.metadata.unwrap().title.as_deref(),
            Some("Soup & bread *fresh*")
        );
    }

    #[test]
    fn ordinary_aliases_and_tags_are_allowed() {
        let parsed = parse_recipe(&with_front_matter(
            "title: &name Soup\nsource: *name\nextra: !note [1, 2.5, true, null, *name]",
        ))
        .unwrap();
        assert_eq!(parsed.metadata.unwrap().source.as_deref(), Some("Soup"));
    }

    #[test]
    fn oversized_recipes_are_refused() {
        assert!(refusal(&"a".repeat(MAX_RECIPE_BYTES + 1)).contains("bytes"));
        assert!(refusal(&"a\n".repeat(MAX_LINES + 1)).contains("lines"));
        for unclosed in ["@a{", "#a{", "~{"] {
            assert!(refusal(&unclosed.repeat(MAX_COMPONENTS + 1)).contains("ingredients"));
        }
    }

    #[test]
    fn front_matter_that_is_costly_to_scan_is_refused() {
        let large = format!("a: {}", "b".repeat(MAX_FRONT_MATTER_BYTES));
        assert!(refusal(&with_front_matter(&large)).contains("front matter is larger"));
        for bracket in ["[", "{", "[ # ]\n", "- ["] {
            let lines = bracket.contains('\n');
            let open = bracket.repeat(if lines { MAX_COMPONENTS - 100 } else { 30_000 });
            assert!(
                refusal(&with_front_matter(&open)).contains("brackets"),
                "{bracket:?}"
            );
        }
        // Fences count wherever they are, as they do for cooklang.
        let later = format!("Stir.\n---  \n{}\n---\n", "[".repeat(100_000));
        assert!(refusal(&later).contains("brackets"));
    }

    #[test]
    fn aliases_that_multiply_are_refused() {
        let nested: String = (1..9)
            .map(|n| {
                format!(
                    "a{n}: &a{n} [{}]\n",
                    vec![format!("*a{}", n - 1); 9].join(", ")
                )
            })
            .collect();
        let long_text = format!(
            "a: &a {}\nb: [{}]",
            "x".repeat(50_000),
            "*a, ".repeat(5_000)
        );
        let as_keys = format!("a: &a {}\n{}", "x".repeat(50_000), "? [*a]\n".repeat(100));
        for yaml in [long_text, as_keys] {
            assert!(refusal(&with_front_matter(&yaml)).contains("aliases"));
        }
        // serde_yaml itself gives up on this one, for cooklang as well.
        let parsed = parse_recipe(&with_front_matter(&format!("a0: &a0 lol\n{nested}")));
        assert!(parsed.unwrap().metadata.is_none());
    }

    #[test]
    fn an_anchor_that_contains_itself_does_no_harm() {
        for yaml in ["a: &a [*a, *a]", "a: &a {b: *a}", "&a a: *a"] {
            // Whether cooklang accepts it does not matter, only that it returns.
            let _ = parse_recipe(&with_front_matter(yaml));
        }
    }
}
