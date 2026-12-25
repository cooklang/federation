//! The size limit must hold while a response is being read.
//!
//! A chunked response has no Content-Length, so nothing announces how large it
//! will get. The fetcher has to stop at the limit instead of buffering whatever
//! the server sends until the request times out.

use federation::crawler::fetcher::Fetcher;
use federation::error::Error;
use std::time::Duration;

const LIMIT: usize = 1024;

fn fetcher() -> Fetcher {
    Fetcher::new("FederationTest/1.0".to_string(), LIMIT).unwrap()
}

#[tokio::test]
async fn stops_reading_a_chunked_response_once_it_passes_the_limit() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/feed.xml")
        .with_status(200)
        .with_chunked_body(|w| {
            w.write_all(&[b'x'; LIMIT + 1])?;
            // Never finish the body: trickle until the client hangs up. A
            // fetcher that waits for the end is still waiting at the timeout.
            loop {
                std::thread::sleep(Duration::from_millis(20));
                w.write_all(b"x")?;
            }
        })
        .expect(1) // refused for good, not retried
        .create_async()
        .await;

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        fetcher().fetch(&format!("{}/feed.xml", server.url())),
    )
    .await
    .expect("the fetcher must not wait for the end of an oversized body");

    assert!(
        matches!(result, Err(Error::Validation(_))),
        "expected a validation error, got {result:?}"
    );
    mock.assert_async().await;
}

#[tokio::test]
async fn accepts_a_chunked_response_of_exactly_the_limit() {
    // Two-byte characters after a one-byte one, written in odd-sized pieces, so
    // that chunk boundaries fall inside characters.
    let body = format!("x{}y", "é".repeat((LIMIT - 2) / 2));
    assert_eq!(body.len(), LIMIT);

    let mut server = mockito::Server::new_async().await;
    let sent = body.clone();
    let mock = server
        .mock("GET", "/feed.xml")
        .with_status(200)
        .with_chunked_body(move |w| {
            for piece in sent.as_bytes().chunks(100) {
                w.write_all(piece)?;
            }
            Ok(())
        })
        .create_async()
        .await;

    let result = fetcher()
        .fetch(&format!("{}/feed.xml", server.url()))
        .await
        .expect("a body of exactly the limit is allowed");

    assert_eq!(result.content, body);
    mock.assert_async().await;
}
