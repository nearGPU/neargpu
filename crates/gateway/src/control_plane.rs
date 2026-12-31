//! The calls of the Gateway to the Control Plane.

use anyhow::{Context, Result, anyhow};
use neargpu_provisioner::{http_client, successful};
use reqwest::{Client, Method, RequestBuilder};
use serde::de::DeserializeOwned;
use std::time::Duration;

/// How long a call may take until its answer is complete. Long, because a hosted Control Plane and its
/// database may have to start first.
const CALL_LIMIT: Duration = Duration::from_secs(30);

/// The address of the Control Plane, and the secret that it asks for.
#[derive(Clone)]
pub struct ControlPlane {
    http: Client,
    url: String,
    internal_secret: String,
}

impl ControlPlane {
    pub fn new(url: &str, internal_secret: String) -> Self {
        let http = http_client().timeout(CALL_LIMIT).build();
        Self {
            http: http.expect("building an HTTP client needs nothing from outside"),
            url: url.trim_end_matches('/').to_string(),
            internal_secret,
        }
    }

    /// A call with the secret. `path` begins with a slash.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.url))
            .header("x-internal-secret", &self.internal_secret)
    }

    /// Reads one of the lists of the catalog.
    pub async fn read<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let list = async {
            let answer = self.request(Method::GET, path).send().await?;
            decoded(&successful(answer)?.bytes().await?)
        };
        list.await.with_context(|| format!("cannot read {path}"))
    }
}

/// Decodes an answer. The error doesn't quote it, because it can hold the credentials of a provider.
pub fn decoded<T: DeserializeOwned>(answer: &[u8]) -> Result<T> {
    serde_json::from_slice(answer).map_err(|err| {
        let (kind, line, column) = (err.classify(), err.line(), err.column());
        anyhow!("{kind:?} error at line {line}, column {column}")
    })
}
