//! What Pluto sends to a server that it reaches over HTTP, and where it sends
//! it.

use std::collections::HashMap;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};

use super::environment::UserEnvironment;
use super::secrets::KnownSecrets;
use super::value::Resolved;
use super::{HttpServer, McpConfigError, McpServerError, ServerUrl};
use crate::credentials::SecretString;

const MAX_REDIRECTS: usize = 3;

/// The headers of every request to one server, and what has to be kept out of
/// the texts that it sends back.
pub(super) struct Headers {
    pub values: HashMap<HeaderName, HeaderValue>,
    pub secrets: KnownSecrets,
}

pub(super) fn resolve_headers(
    server: &HttpServer,
    user: &UserEnvironment,
) -> Result<Headers, McpServerError> {
    let mut values = HashMap::new();
    let mut secrets: Vec<SecretString> = server.url().secrets().collect();
    for (name, source) in server.headers() {
        let Resolved { value, inserted } = source.resolve_parts(|var| user.get(var))?;
        // A server can quote one of them without the text around it.
        let inserted = inserted.iter().map(|value| value.expose().trim());
        secrets.extend(inserted.map(SecretString::from));
        let mut header = HeaderValue::from_str(value.expose())
            .map_err(|_| McpConfigError::InvalidHeaderValue(name.clone()))?;
        header.set_sensitive(true);
        let name =
            HeaderName::try_from(name.as_str()).map_err(|_| McpConfigError::InvalidHeaderName)?;
        // A server reads the value without the spaces around it, and can quote
        // a token without the scheme before it, as in `Bearer <token>`.
        let trimmed = value.expose().trim();
        let token = trimmed.split_once(' ').map(|(_, token)| token.trim());
        secrets.extend(token.map(SecretString::from));
        secrets.push(SecretString::from(trimmed));
        values.insert(name, header);
    }
    Ok(Headers {
        values,
        secrets: KnownSecrets::new(secrets),
    })
}

/// A client for one server.
pub(super) fn client(url: &ServerUrl) -> Result<Client, McpServerError> {
    let mut builder = Client::builder()
        // Each request has a connection of its own, so that none is sent again
        // because a connection that was used before turned out to be closed.
        .pool_max_idle_per_host(0)
        .retry(reqwest::retry::never())
        .redirect(redirects());
    if url.is_loopback() {
        // A proxy would get the headers, unencrypted for `http`.
        builder = builder.no_proxy();
    }
    builder.build().map_err(|error| McpServerError::HttpClient {
        reason: error.to_string(),
    })
}

fn redirects() -> Policy {
    Policy::custom(|attempt| {
        if may_follow(attempt.status(), attempt.previous(), attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Only a redirect that keeps the message and stays on the server. Another
/// origin would get the headers, and a change of the scheme is one.
/// `previous` holds the URLs of the request so far, the first one first.
fn may_follow(status: StatusCode, previous: &[Url], next: &Url) -> bool {
    let keeps_message = matches!(
        status,
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
    );
    let same_origin = previous
        .first()
        .is_some_and(|first| first.origin() == next.origin());
    keeps_message && same_origin && previous.len() <= MAX_REDIRECTS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirect_is_followed_only_on_the_same_server() {
        let url = |text| Url::parse(text).unwrap();
        let first = url("https://example.com/mcp");
        let follows = |status, next| may_follow(status, std::slice::from_ref(&first), &url(next));
        for status in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            assert!(follows(status, "https://example.com/other"));
            assert!(follows(status, "https://EXAMPLE.com:443/other"));
            for elsewhere in [
                "http://example.com/mcp",
                "http://example.com:443/mcp",
                "https://example.com:444/mcp",
                "https://www.example.com/mcp",
                "https://example.org/mcp",
            ] {
                assert!(!follows(status, elsewhere), "{elsewhere}");
            }
        }
        // These turn a POST into a GET.
        for status in [301, 302, 303] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(!follows(status, "https://example.com/other"), "{status}");
        }
    }

    #[test]
    fn a_redirect_is_followed_only_a_few_times() {
        let url = Url::parse("https://example.com/mcp").unwrap();
        let follows = |times: usize| {
            let previous = vec![url.clone(); times];
            may_follow(StatusCode::TEMPORARY_REDIRECT, &previous, &url)
        };
        assert!(follows(MAX_REDIRECTS));
        assert!(!follows(MAX_REDIRECTS + 1));
    }
}
