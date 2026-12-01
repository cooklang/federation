//! The crawler fetches URLs supplied by feed owners. It must not be steered at
//! this machine or its private network, whether by a host name that resolves
//! there or by a redirect. The /validate page has the same tests beside
//! `feed_validation`.

use federation::crawler::fetcher::Fetcher;
use std::time::{Duration, Instant};

fn fetcher() -> Fetcher {
    Fetcher::new("FederationTest/1.0".to_string(), 5_242_880).unwrap()
}

fn port_of(server: &mockito::ServerGuard) -> u16 {
    server.socket_address().port()
}

#[tokio::test]
async fn fetcher_refuses_a_host_name_that_resolves_to_loopback() {
    let mut internal = mockito::Server::new_async().await;
    let secret = internal
        .mock("GET", "/secret.txt")
        .with_body("internal")
        .expect(0)
        .create_async()
        .await;

    // `localhost` stands in for an attacker-owned name such as 127.0.0.1.nip.io.
    let url = format!("http://localhost:{}/secret.txt", port_of(&internal));
    let result = fetcher().fetch(&url).await;

    assert!(result.is_err(), "fetched an internal address: {result:?}");
    secret.assert_async().await;
}

#[tokio::test]
async fn fetcher_does_not_retry_a_refused_address() {
    let internal = mockito::Server::new_async().await;
    let url = format!("http://localhost:{}/secret.txt", port_of(&internal));

    let started = Instant::now();
    let result = fetcher().fetch(&url).await;

    assert!(result.is_err());
    // The first retry backoff is one second.
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "refusal took {:?}, so it was retried",
        started.elapsed()
    );
}

#[tokio::test]
async fn fetcher_refuses_a_redirect_to_a_loopback_address() {
    let mut internal = mockito::Server::new_async().await;
    let secret = internal
        .mock("GET", "/secret.txt")
        .with_body("internal")
        .expect(0)
        .create_async()
        .await;

    let mut feed_host = mockito::Server::new_async().await;
    feed_host
        .mock("GET", "/recipe.cook")
        .with_status(302)
        .with_header(
            "location",
            &format!("http://127.0.0.1:{}/secret.txt", port_of(&internal)),
        )
        .create_async()
        .await;

    let result = fetcher()
        .fetch(&format!("{}/recipe.cook", feed_host.url()))
        .await;

    assert!(result.is_err(), "followed a redirect inwards: {result:?}");
    secret.assert_async().await;
}

#[tokio::test]
async fn fetcher_refuses_a_redirect_to_a_name_that_resolves_to_loopback() {
    let mut internal = mockito::Server::new_async().await;
    let secret = internal
        .mock("GET", "/secret.txt")
        .with_body("internal")
        .expect(0)
        .create_async()
        .await;

    let mut feed_host = mockito::Server::new_async().await;
    feed_host
        .mock("GET", "/recipe.cook")
        .with_status(302)
        .with_header(
            "location",
            &format!("http://localhost:{}/secret.txt", port_of(&internal)),
        )
        .create_async()
        .await;

    let result = fetcher()
        .fetch(&format!("{}/recipe.cook", feed_host.url()))
        .await;

    assert!(result.is_err(), "followed a redirect inwards: {result:?}");
    secret.assert_async().await;
}
