//! The rule for redirects, for every call that carries a key, a token or a prompt.

use reqwest::{ClientBuilder, Url, redirect::Policy};

/// An HTTP client that follows a redirect only if scheme, host and port stay the same.
///
/// By itself, `reqwest` follows a redirect to any server. It removes `Authorization` then, but not headers
/// such as `x-api-key`, and it can repeat the body. So secrets would go to a server that nobody has
/// configured.
pub fn http_client() -> ClientBuilder {
    reqwest::Client::builder().redirect(Policy::custom(|attempt| {
        let asked = attempt.previous().last();
        if asked.is_some_and(|asked| same_server(asked, attempt.url())) {
            // Up to ten in a row
            return Policy::default().redirect(attempt);
        }
        let error = leads_to(attempt.url());
        attempt.error(error)
    }))
}

fn same_server(asked: &Url, next: &Url) -> bool {
    asked.origin() == next.origin()
}

/// Where a redirect leads that is not followed. The rest of the address can hold a secret of its own.
pub(crate) fn leads_to(address: &Url) -> String {
    let server = address.origin().ascii_serialization();
    format!("it leads to {server}, which is not the configured server, so nothing was sent there")
}

#[cfg(test)]
mod tests {
    use super::*;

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
                let error = leads_to(&next);
                assert!(
                    error.starts_with(&format!("it leads to {server}, ")),
                    "{error}"
                );
                assert!(!error.contains("hidden"), "{error}");
            }
        }
    }
}
