//! The rule for redirects, for every call that carries a key, a token or a prompt.

use anyhow::{Result, ensure};
use reqwest::{ClientBuilder, Response, Url, redirect::Policy};

/// An HTTP client that follows a redirect only if scheme, host and port stay the same.
///
/// By itself, `reqwest` follows a redirect to any server. It removes `Authorization` then, but not headers
/// such as `x-api-key`, and it can repeat the body. So secrets would go to a server that nobody has
/// configured.
#[expect(clippy::disallowed_methods)]
pub fn http_client() -> ClientBuilder {
    reqwest::Client::builder().redirect(Policy::custom(|attempt| {
        let asked = attempt.previous().last();
        if asked.is_some_and(|asked| same_server(asked, attempt.url())) {
            // Up to ten in a row
            return Policy::default().redirect(attempt);
        }
        let server = server_of(attempt.url());
        attempt.error(format!(
            "it leads to {server}, which is not the configured server, so nothing was sent there"
        ))
    }))
}

fn same_server(asked: &Url, next: &Url) -> bool {
    asked.origin() == next.origin()
}

/// The scheme, host and port of an address. The rest can hold a secret of its own.
fn server_of(address: &Url) -> String {
    address.origin().ascii_serialization()
}

/// Returns the answer if the call has succeeded.
///
/// `reqwest` hands over a redirect without a usable address as the answer, and its own
/// `error_for_status` finds nothing wrong with that.
pub fn successful(answer: Response) -> Result<Response> {
    let answer = answer.error_for_status()?;
    let status = answer.status();
    ensure!(status.is_success(), "the answer has the status {status}");
    Ok(answer)
}

/// Says where an answer with this status and this `Location` leads, if it is a redirect. For libraries
/// that follow none, and don't name the server in their errors.
pub fn describe_redirect(status: u16, location: Option<&str>) -> Option<String> {
    let location = location.filter(|_| (300..400).contains(&status))?;
    let server = server_of(&Url::parse(location).ok()?);
    Some(format!(
        "the answer is a redirect to {server}, which is not followed"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::ApiStandIn;

    #[test]
    fn a_redirect_is_followed_only_within_the_same_server() {
        const SAME: Option<&str> = None;
        for (asked, location, elsewhere) in [
            ("https://api.example.com/v2/pods", "/v2/pods/", SAME),
            ("https://api.example.com/v2/pods", "../v3?a=b#c", SAME),
            (
                "https://api.example.com/v2",
                "HTTPS://API.example.com:443/",
                SAME,
            ),
            (
                "http://api.example.com/v2",
                "http://api.example.com:80/v2/",
                SAME,
            ),
            ("http://127.0.0.1:3001/a", "http://127.0.0.1:3001/b", SAME),
            (
                "http://api.example.com/v2",
                "https://api.example.com/v2",
                Some("https://api.example.com"),
            ),
            (
                "https://api.example.com/v2",
                "http://api.example.com/v2",
                Some("http://api.example.com"),
            ),
            (
                "https://api.example.com/v2",
                "http://api.example.com:443/v2",
                Some("http://api.example.com:443"),
            ),
            (
                "https://api.example.com/v2",
                "https://api.example.com:8443/v2?token=hidden",
                Some("https://api.example.com:8443"),
            ),
            (
                "http://127.0.0.1:3001/a",
                "http://localhost:3001/a",
                Some("http://localhost:3001"),
            ),
            (
                "https://api.example.com/v2",
                "//www.example.com/hidden",
                Some("https://www.example.com"),
            ),
            (
                "https://api.example.com/v2",
                "https://api.example.com.example.net/",
                Some("https://api.example.com.example.net"),
            ),
            (
                "https://api.example.com/v2",
                "https://api.example.com@example.net/",
                Some("https://example.net"),
            ),
            (
                "https://api.example.com/v2",
                r"\\example.net\hidden",
                Some("https://example.net"),
            ),
        ] {
            let asked = Url::parse(asked).unwrap();
            let next = asked.join(location).unwrap();
            assert_eq!(
                same_server(&asked, &next),
                elsewhere.is_none(),
                "{location}"
            );
            if let Some(server) = elsewhere {
                assert_eq!(server_of(&next), server, "{location}");
            }
        }
    }

    #[test]
    fn a_redirect_is_described_without_its_path() {
        for (status, location, described) in [
            (
                307,
                Some("https://example.net:8443/new?token=hidden"),
                Some("the answer is a redirect to https://example.net:8443, which is not followed"),
            ),
            (307, Some("/new"), None),
            (307, Some("http://"), None),
            (307, None, None),
            (201, Some("https://example.net/pods/1"), None),
        ] {
            let description = describe_redirect(status, location);
            assert_eq!(description.as_deref(), described, "{status} {location:?}");
        }
    }

    #[tokio::test]
    async fn only_a_success_counts_as_one() {
        for (status, succeeds) in [
            ("200 OK", true),
            ("201 Created", true),
            ("204 No Content", true),
            ("300 Multiple Choices", false),
            ("302 Found", false),
            ("304 Not Modified", false),
            ("401 Unauthorized", false),
            ("502 Bad Gateway", false),
        ] {
            let api = ApiStandIn::answering(status, "").await;
            let request = http_client().build().unwrap().get(&api.url);
            let answer = successful(request.send().await.unwrap());
            assert_eq!(answer.is_ok(), succeeds, "{status}");
            if let Err(err) = answer {
                assert!(format!("{err:#}").contains(status), "{err:#}");
            }
        }
    }
}
