//! HTTP client for fetching URLs that other people chose: feed URLs, the
//! enclosures inside feeds, and whatever a visitor types into /validate.
//!
//! [`validate_url`] can only judge the text of a URL. It cannot see where a
//! host name points, and it is not consulted when a server answers with a
//! redirect. A client built here closes both gaps:
//!
//! - host names are resolved by [`PublicOnlyResolver`], which refuses a name
//!   if any of its addresses is not public. The connection is then made to
//!   exactly the addresses that were checked, so a name cannot answer with one
//!   address for the check and another for the connection;
//! - every redirect hop goes through [`validate_url`] before it is followed,
//!   and its host name through the same resolver.
//!
//! IP-literal hosts are never passed to a resolver, so the first URL of a
//! request must still be checked by the caller with [`validate_url`].

use crate::error::{Error, Result};
use crate::utils::validation::{is_public_ip, validate_url};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{redirect, ClientBuilder, Response};
use std::error::Error as StdError;
use std::fmt;
use std::net::SocketAddr;
use tracing::warn;

const MAX_REDIRECTS: usize = 10;

/// A request was refused because of where it would have connected.
#[derive(Debug)]
pub struct BlockedDestination(String);

impl fmt::Display for BlockedDestination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for BlockedDestination {}

/// DNS resolver that refuses names resolving to non-public addresses.
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();

            if let Some(internal) = addrs.iter().find(|addr| !is_public_ip(&addr.ip())) {
                warn!(
                    "Security: Blocked host {} resolving to non-public address {}",
                    host,
                    internal.ip()
                );
                return Err(Box::new(BlockedDestination(format!(
                    "{host} resolves to a non-public address"
                ))) as Box<dyn StdError + Send + Sync>);
            }

            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match validate_url(attempt.url().as_str()) {
            Ok(_) => attempt.follow(),
            Err(e) => {
                let reason = format!("redirect to {} refused: {e}", attempt.url());
                attempt.error(BlockedDestination(reason))
            }
        }
    })
}

/// A client builder with the guards described in the module documentation.
///
/// Proxies are switched off: a proxy would do the name resolution itself and
/// the resolver here would never see the destination.
pub fn client_builder() -> ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(PublicOnlyResolver)
        .redirect(redirect_policy())
        .no_proxy()
}

/// The reason a request was refused by the guards, if that is why it failed.
pub fn blocked_reason(error: &reqwest::Error) -> Option<String> {
    let mut source: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(e) = source {
        if let Some(blocked) = e.downcast_ref::<BlockedDestination>() {
            return Some(blocked.to_string());
        }
        source = e.source();
    }
    None
}

/// Convert a request error, reporting a refusal as a validation error rather
/// than as a network failure.
pub fn into_error(error: reqwest::Error) -> Error {
    match blocked_reason(&error) {
        Some(reason) => Error::Validation(reason),
        None => Error::Http(error),
    }
}

/// Read a UTF-8 body of at most `max_size` bytes: see [`read_bytes`].
pub async fn read_text(response: Response, max_size: usize) -> Result<String> {
    String::from_utf8(read_bytes(response, max_size).await?)
        .map_err(|e| Error::FeedParse(format!("Invalid UTF-8 in response: {e}")))
}

/// Read a body chunk by chunk and give up as soon as it passes the limit.
///
/// A chunked response announces no length, so the limit has to hold while the
/// body arrives: a server may send for as long as the timeout allows.
pub async fn read_bytes(mut response: Response, max_size: usize) -> Result<Vec<u8>> {
    let url = response.url().clone();
    let mut bytes = Vec::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.with_url(url.clone()))?
    {
        if chunk.len() > max_size - bytes.len() {
            return Err(Error::Validation(format!(
                "Feed size exceeds maximum {max_size}"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[tokio::test]
    async fn resolver_refuses_a_name_that_resolves_to_loopback() {
        let result = PublicOnlyResolver
            .resolve(Name::from_str("localhost").unwrap())
            .await;

        let error = result.err().expect("localhost must not resolve");
        assert!(error.downcast_ref::<BlockedDestination>().is_some());
    }
}
