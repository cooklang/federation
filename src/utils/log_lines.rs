//! One log event, one line: log messages quote URLs, query parameters and feed
//! entry ids, and a line break in one of those would let its author write log
//! lines of their own.

use std::io::{self, Write};
use tracing_subscriber::fmt::MakeWriter;

/// Wraps the log's writer and escapes the line breaks inside each event. The
/// `fmt` layer escapes the other control characters itself.
#[derive(Clone, Copy, Debug)]
pub struct SingleLine<M>(pub M);

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for SingleLine<M> {
    type Writer = SingleLineWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        SingleLineWriter(self.0.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        SingleLineWriter(self.0.make_writer_for(meta))
    }
}

/// See [`SingleLine`]. The `fmt` layer hands over each event in one piece.
pub struct SingleLineWriter<W>(W);

impl<W: Write> Write for SingleLineWriter<W> {
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        let (text, end) = match event.strip_suffix(b"\n") {
            Some(text) => (text, &b"\n"[..]),
            None => (event, &b""[..]),
        };
        if !text.iter().any(|byte| matches!(byte, b'\n' | b'\r')) {
            self.0.write_all(event)?;
            return Ok(event.len());
        }

        let mut line = Vec::with_capacity(event.len() + 16);
        for &byte in text {
            match byte {
                b'\n' => line.extend_from_slice(b"\\n"),
                b'\r' => line.extend_from_slice(b"\\r"),
                _ => line.push(byte),
            }
        }
        line.extend_from_slice(end);
        self.0.write_all(&line)?;
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_message_cannot_add_log_lines() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(SingleLine(move || writer.clone()))
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("Käse: {}", "1\r\n2026-01-01T00:00:00Z ERROR forged");
            tracing::error!(id = "a\nforged", "second");
        });

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(log.contains("Käse: 1\\r\\n2026-01-01"), "{log}");
        assert!(log.ends_with('\n'));
    }
}
