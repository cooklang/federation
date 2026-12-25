//! Limits on the fields shown on every recipe card. Publishers write them, and
//! a list page or search response repeats them for up to 100 recipes.

use std::borrow::Cow;

/// Longest recipe title, feed title or feed author, in characters.
pub const MAX_TITLE_CHARS: usize = 300;

/// Longest recipe summary, in characters.
pub const MAX_SUMMARY_CHARS: usize = 2_000;

/// Longest URL or entry id stored, in bytes.
pub const MAX_URL_BYTES: usize = 2_048;

/// `text` cut to `max_chars` characters, the last of them `…`, if it is longer.
pub fn shorten(text: &str, max_chars: usize) -> Cow<'_, str> {
    // Finding this character reads no further than the limit.
    if text.char_indices().nth(max_chars).is_none() {
        return Cow::Borrowed(text);
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    Cow::Owned(format!("{}…", kept.trim_end()))
}

/// `url` if it is an http(s) URL of a reasonable length. Leaves out `data:`
/// URLs, which carry a whole image.
pub fn web_url(url: &str) -> Option<&str> {
    let scheme = url.split_once("://")?.0;
    let is_web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    (is_web && url.len() <= MAX_URL_BYTES).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_on_a_character_boundary() {
        assert_eq!(shorten("Käse", 4), "Käse");
        assert_eq!(shorten("Käsekuchen", 5), "Käse…");
        assert_eq!(shorten("a cake", 3), "a…");
        assert_eq!(shorten("", 3), "");
    }

    #[test]
    fn only_web_urls_of_a_reasonable_length_are_kept() {
        assert!(web_url("https://example.com/a.jpg").is_some());
        assert!(web_url("HTTP://example.com/a.jpg").is_some());
        assert!(web_url("data:image/png;base64,AAAA").is_none());
        assert!(web_url("javascript://example.com/%0aalert(1)").is_none());
        assert!(web_url("/a.jpg").is_none());

        let longest = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES - 20));
        assert!(web_url(&longest).is_some());
        assert!(web_url(&format!("{longest}a")).is_none());
    }
}
