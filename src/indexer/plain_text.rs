//! Turns Cooklang source into the plain prose a searcher expects to match.
//!
//! Raw `.cook` files carry markup (`@olive oil{2%tbsp}`, `#bowl{}`, `~{1%minute}`),
//! comments and YAML frontmatter. Indexing that verbatim pollutes the term
//! dictionary with units, quantities and metadata keys, and splits multi-word
//! ingredient names in odd places. We index the rendered text instead.

use crate::indexer::cooklang_parser::{parse_recipe, StepItem};
use crate::indexer::parse_limits::MAX_RECIPE_BYTES;

/// The searchable prose of a recipe: step text with ingredient and cookware
/// names inlined, section names, notes and the description. Quantities, units,
/// timers, comments and frontmatter are dropped.
pub fn instructions_text(content: &str) -> String {
    match parse_recipe(content) {
        Ok(parsed) => {
            let mut out = String::new();

            if let Some(description) = parsed
                .metadata
                .as_ref()
                .and_then(|m| m.description.as_ref())
            {
                push_line(&mut out, description);
            }

            for section in &parsed.sections {
                if let Some(name) = &section.name {
                    push_line(&mut out, name);
                }
                for step in &section.steps {
                    let mut line = String::new();
                    for item in &step.items {
                        match item {
                            StepItem::Text { value } => line.push_str(value),
                            StepItem::Ingredient { name, .. } | StepItem::Cookware { name, .. } => {
                                line.push_str(name)
                            }
                            StepItem::Timer { .. } | StepItem::Quantity { .. } => {}
                        }
                    }
                    push_line(&mut out, &line);
                }
                for note in &section.notes {
                    push_line(&mut out, note);
                }
            }

            out
        }
        // No more of it than of a recipe that parses.
        Err(_) => {
            let end = content.floor_char_boundary(MAX_RECIPE_BYTES);
            strip_markup(&content[..end])
        }
    }
}

fn push_line(out: &mut String, text: &str) {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&text);
}

/// Best-effort fallback for content the parser rejects: drop frontmatter,
/// comments, `{...}` blocks and the `@`/`#`/`~` markers.
fn strip_markup(content: &str) -> String {
    let body = content
        .strip_prefix("---")
        .and_then(|rest| rest.find("\n---").map(|end| &rest[end + 4..]))
        .unwrap_or(content);

    let mut out = String::new();
    let mut in_block_comment = false;
    for line in body.lines() {
        let mut line = line.to_string();
        if in_block_comment {
            match line.find("-]") {
                Some(end) => {
                    line = line[end + 2..].to_string();
                    in_block_comment = false;
                }
                None => continue,
            }
        }
        let (mut line, unterminated) = blank_spans(&line, "[-", "-]");
        if unterminated {
            in_block_comment = true;
        }
        if let Some(comment) = line.find("--") {
            line.truncate(comment);
        }
        let (line, _) = blank_spans(&line, "{", "}");
        let cleaned: String = line
            .chars()
            .filter(|c| !matches!(c, '@' | '#' | '~'))
            .collect();
        push_line(&mut out, &cleaned);
    }
    out
}

/// Replaces each `open`...`close` span in `line` with a space. An unterminated
/// span drops the rest of the line, and the returned flag is then `true`.
///
/// Feed content is untrusted and a line can be megabytes long, so this copies
/// forward in a single pass: editing the line in place and searching it again
/// from the start would be quadratic in the number of spans.
fn blank_spans(line: &str, open: &str, close: &str) -> (String, bool) {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let span = &rest[start..];
        match span.find(close) {
            Some(len) => {
                out.push(' ');
                rest = &span[len + close.len()..];
            }
            None => return (out, true),
        }
    }
    out.push_str(rest);
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_steps_with_ingredient_names_and_without_quantities() {
        let text = instructions_text(
            "---\ntitle: Dressing\n---\nWhisk @olive oil{2%tbsp} in a #bowl{} for ~{1%minute}.\n",
        );
        assert_eq!(text, "Whisk olive oil in a bowl for .");
    }

    #[test]
    fn drops_comments_and_frontmatter_keys() {
        let text =
            instructions_text("---\nservings: 4\n---\nStir. -- secret\n[- hidden -]\nServe.\n");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("hidden"), "{text}");
        assert!(!text.contains("servings"), "{text}");
        assert!(text.contains("Stir."), "{text}");
        assert!(text.contains("Serve."), "{text}");
    }

    #[test]
    fn fallback_strips_markup_when_parser_fails() {
        let text = strip_markup(
            "---\ntitle: X\n---\nAdd @sugar{1%cup} -- sweet\n[- note -]\nMix #pan{}.\n",
        );
        assert_eq!(text, "Add sugar\nMix pan .");
    }

    #[test]
    fn fallback_handles_adjacent_nested_and_unterminated_spans() {
        // `[-]` is a complete comment, and the first closer ends a span.
        assert_eq!(strip_markup("a[-]b[- x -]c"), "a b c");
        assert_eq!(strip_markup("a [- b [- c -] d -] e"), "a d -] e");
        assert_eq!(strip_markup("a{b{c}d}e{}f"), "a d}e f");
        // An unterminated block comment runs on to the closer on a later line,
        // even when it opens behind a `--`.
        assert_eq!(strip_markup("a [- b\nc\nd -] e"), "a\ne");
        assert_eq!(strip_markup("a -- [- b\nc -] d"), "a\nd");
        // `--` cuts the line before braces are matched.
        assert_eq!(strip_markup("a { -- } b\nc"), "a\nc");
        assert_eq!(strip_markup("é[- ü -]ñ{ö}ß"), "é ñ ß");
    }

    #[test]
    fn only_the_start_of_an_oversized_recipe_is_indexed() {
        let text = instructions_text(&"é ".repeat(MAX_RECIPE_BYTES));
        assert!(text.starts_with("é é"));
        assert!(text.len() <= MAX_RECIPE_BYTES);
    }

    /// Over a million spans on one line: this only finishes in reasonable time
    /// if a span does not cost a pass over the whole line.
    #[test]
    fn fallback_is_linear_in_the_length_of_a_line() {
        let comments = format!("Stir.\n--{}\nServe.", "[-]".repeat(1_700_000));
        assert_eq!(strip_markup(&comments), "Stir.\nServe.");

        let braces = format!("Stir.\nMix{}well\nServe.", "{}".repeat(2_500_000));
        assert_eq!(strip_markup(&braces), "Stir.\nMix well\nServe.");
    }
}
