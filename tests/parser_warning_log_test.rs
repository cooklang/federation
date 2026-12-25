// Parser warnings are recipe-controlled: logging them must stay bounded.
//
// The only test in this file, so that no other test in the process can touch
// tracing's global callsite cache while it captures output.
use std::io::Write;
use std::sync::{Arc, Mutex};

use federation::indexer::cooklang_parser::{parse_recipe, parse_recipe_for_view};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn logged(run: impl FnOnce()) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let bytes = captured.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn parser_warnings_do_not_flood_the_log() {
    // A timer without a unit is one warning each.
    let recipe = "Wait ~{5}.\n".repeat(5_000);

    let log = logged(|| {
        let parsed = parse_recipe(&recipe).unwrap();
        assert_eq!(parsed.timers.len(), 5_000);
    });
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("5000 in total"), "{log}");
    assert!(log.len() < 1_000, "{log}");

    let log = logged(|| {
        let parsed = parse_recipe_for_view(&recipe).unwrap();
        assert_eq!(parsed.timers.len(), 5_000);
    });
    assert_eq!(log, "");
}
