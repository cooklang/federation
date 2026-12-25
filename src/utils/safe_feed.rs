//! Feed parsing for documents that other people wrote.
//!
//! feed-rs has no limits of its own. It recurses once per nested category, it
//! copies feed-level values into every entry (and entry-level media into every
//! media group), and some values make it panic. [`parse`] looks through the
//! document first, refuses one that would be out of proportion, and turns a
//! panic into an error.

use crate::error::{Error, Result};
use feed_rs::model::Feed;
use quick_xml::encoding::DecodingReader;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::de::IgnoredAny;
use serde::Deserialize;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Most entries a feed may list. Sites with more recipes page their feed.
pub const MAX_FEED_ENTRIES: usize = 10_000;

/// Deepest nesting of XML elements.
const MAX_ELEMENT_DEPTH: usize = 200;

/// Most bytes feed-rs may be made to copy out of shared values.
const MAX_COPIED_BYTES: usize = 32 * 1024 * 1024;

/// Parse an RSS, Atom or JSON feed. CPU-bound: async callers with a document
/// from outside run it with `spawn_blocking`.
pub fn parse(content: &str) -> Result<Feed> {
    // The same choice feed-rs makes between its two parsers.
    match content.bytes().find(|b| matches!(b, b'<' | b'{')) {
        Some(b'<') => check_xml(content)?,
        Some(_) => check_json(content)?,
        None => {}
    }

    catch_unwind(AssertUnwindSafe(|| {
        feed_rs::parser::parse(content.as_bytes())
    }))
    .map_err(|_| Error::FeedParse("Failed to parse feed: invalid value".to_string()))?
    .map_err(|e| Error::FeedParse(format!("Failed to parse feed: {e}")))
}

fn too_large(what: &str) -> Error {
    Error::FeedParse(format!("Feed refused: {what}"))
}

fn too_many_entries() -> Error {
    too_large(&format!("more than {MAX_FEED_ENTRIES} entries"))
}

/// Walk the XML once, without recursion, reading it exactly as feed-rs does
/// (a declared encoding included). A document that is not well-formed passes:
/// saying what is wrong with it is feed-rs's job.
fn check_xml(content: &str) -> Result<()> {
    let mut reader = Reader::from_reader(DecodingReader::new(content.as_bytes()));
    let config = reader.config_mut();
    config.expand_empty_elements = true;
    config.trim_markup_names_in_closing_tags = true;

    let mut buffer = Vec::new();
    let mut depth = 0usize;
    let mut entries = 0usize;
    // The innermost entry: where it began and how many media groups it has.
    let mut entry_start = 0;
    let mut groups = 0usize;
    let mut copied = 0usize;
    let mut last_error_at = None;

    loop {
        buffer.clear();
        let position = reader.buffer_position();
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Decl(declaration)) => {
                if let Some(encoding) = declaration.encoder() {
                    reader.get_mut().set_encoding(encoding);
                }
            }
            Ok(Event::Start(element)) => {
                depth += 1;
                if depth > MAX_ELEMENT_DEPTH {
                    return Err(too_large("elements are nested too deeply"));
                }
                match element.local_name().as_ref() {
                    "entry" | "item" => {
                        entries += 1;
                        if entries > MAX_FEED_ENTRIES {
                            return Err(too_many_entries());
                        }
                        entry_start = position;
                        groups = 0;
                    }
                    "group" => groups += 1,
                    _ => {}
                }
            }
            Ok(Event::End(element)) => {
                depth = depth.saturating_sub(1);
                if matches!(element.local_name().as_ref(), "entry" | "item") {
                    let size = position.saturating_sub(entry_start) as usize;
                    copied = copied.saturating_add(size.saturating_mul(groups));
                    if copied > MAX_COPIED_BYTES {
                        return Err(too_large("too many media groups"));
                    }
                }
            }
            Ok(Event::Eof) => return Ok(()),
            Ok(_) => {}
            // feed-rs skips over some errors, so carry on like it does, unless
            // the reader is stuck.
            Err(_) => {
                let at = reader.buffer_position();
                if last_error_at == Some(at) {
                    return Ok(());
                }
                last_error_at = Some(at);
            }
        }
    }
}

/// feed-rs copies the authors of a JSON feed into each item without any.
fn check_json(content: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Outline {
        author: Option<Author>,
        authors: Option<Vec<Author>>,
        items: Option<Vec<IgnoredAny>>,
    }
    #[derive(Deserialize)]
    struct Author {
        name: Option<String>,
        url: Option<String>,
    }

    // Not a JSON feed: feed-rs says why.
    let Ok(outline) = serde_json::from_str::<Outline>(content) else {
        return Ok(());
    };
    let items = outline.items.map_or(0, |items| items.len());
    if items > MAX_FEED_ENTRIES {
        return Err(too_many_entries());
    }
    let author_bytes: usize = outline
        .author
        .iter()
        .chain(outline.authors.iter().flatten())
        .map(|author| {
            let text = |value: &Option<String>| value.as_ref().map_or(0, String::len);
            100 + text(&author.name) + text(&author.url)
        })
        .sum();
    if author_bytes.saturating_mul(items) > MAX_COPIED_BYTES {
        return Err(too_large("too many authors"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITUNES: &str = "http://www.itunes.com/dtds/podcast-1.0.dtd";

    fn rss(body: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><rss version=\"2.0\" xmlns:itunes=\"{ITUNES}\" \
             xmlns:media=\"http://search.yahoo.com/mrss/\"><channel><title>t</title>{body}</channel></rss>"
        )
    }

    fn nested_categories(depth: usize) -> String {
        format!(
            "{}{}",
            "<itunes:category text=\"a\">".repeat(depth),
            "</itunes:category>".repeat(depth)
        )
    }

    fn refusal(content: &str) -> String {
        parse(content).unwrap_err().to_string()
    }

    #[test]
    fn ordinary_feeds_parse() {
        let item = "<item><title>Soup</title><guid>1</guid></item>";
        assert_eq!(parse(&rss(item)).unwrap().entries.len(), 1);

        let json = r#"{"version":"https://jsonfeed.org/version/1.1","title":"t",
            "authors":[{"name":"A"}],"items":[{"id":"1","title":"Soup"}]}"#;
        assert_eq!(parse(json).unwrap().entries.len(), 1);
    }

    #[test]
    fn nesting_up_to_the_limit_parses_and_beyond_it_is_refused() {
        // `rss` and `channel` are the first two levels.
        assert!(parse(&rss(&nested_categories(MAX_ELEMENT_DEPTH - 2))).is_ok());
        assert!(refusal(&rss(&nested_categories(MAX_ELEMENT_DEPTH - 1))).contains("nested"));
        assert!(refusal(&rss(&nested_categories(100_000))).contains("nested"));
    }

    #[test]
    fn nesting_is_seen_behind_an_error_feed_rs_skips() {
        let body = format!("<a>&#xFFFFFFFF;</a></b>{}", nested_categories(100_000));
        assert!(parse(&rss(&body)).is_err());
    }

    #[test]
    fn a_declared_encoding_does_not_hide_the_nesting() {
        for encoding in [
            "utf-7",
            "utf-16",
            "iso-2022-jp",
            "windows-1252",
            "shift_jis",
        ] {
            let feed = rss(&nested_categories(100_000)).replacen(
                "version=\"1.0\"",
                &format!("version=\"1.0\" encoding=\"{encoding}\""),
                1,
            );
            assert!(parse(&feed).is_err(), "{encoding}");
        }
    }

    #[test]
    fn a_value_feed_rs_panics_on_is_an_error() {
        let feed = rss("<item><title>x</title>\
             <itunes:duration>18446744073709551615.9999999999</itunes:duration></item>");
        assert!(refusal(&feed).contains("invalid value"));
    }

    #[test]
    fn too_many_entries_are_refused() {
        assert!(parse(&rss(&"<item/>".repeat(MAX_FEED_ENTRIES))).is_ok());
        assert!(refusal(&rss(&"<item/>".repeat(MAX_FEED_ENTRIES + 1))).contains("entries"));

        let json = format!(
            r#"{{"version":"https://jsonfeed.org/version/1","title":"t","items":[{}{{}}]}}"#,
            "{},".repeat(MAX_FEED_ENTRIES)
        );
        assert!(refusal(&json).contains("entries"));
    }

    #[test]
    fn values_copied_into_many_places_are_refused() {
        let item = format!(
            "<item><media:description>{}</media:description>{}</item>",
            "x".repeat(100_000),
            "<media:group><media:content url=\"http://a/b\"/></media:group>".repeat(1_000)
        );
        assert!(refusal(&rss(&item)).contains("media groups"));

        let json = format!(
            r#"{{"version":"https://jsonfeed.org/version/1","title":"t",
                "author":{{"name":"{}"}},"items":[{}{{}}]}}"#,
            "x".repeat(100_000),
            "{},".repeat(1_000)
        );
        assert!(refusal(&json).contains("authors"));
    }
}
