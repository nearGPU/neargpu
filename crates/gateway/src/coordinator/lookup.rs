//! Asks the Control Plane for the deployment of a model, by exactly the names that the client uses.

use super::ScaleToZeroCoordinator;
use anyhow::{Error, Result, anyhow, bail};
use neargpu_protocol::ResolvedDeploymentTopology;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;

/// Every character that could mean something in a path.
const NOT_PLAIN: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// A name that a client has sent, for errors and for the log. It stays on one line, invisible characters
/// can be seen, and only the beginning of a very long one is there.
pub(super) fn shown(name: &str) -> String {
    let mut chars = name.escape_debug();
    let mut shown: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        shown.push('…');
    }
    shown
}

impl ScaleToZeroCoordinator {
    pub(super) async fn fetch_deployment_topology(
        &self,
        model_id: &str,
        target_provider: Option<&str>,
    ) -> Result<ResolvedDeploymentTopology> {
        let unknown = || {
            let model = shown(model_id);
            match target_provider.map(shown) {
                Some(provider) => {
                    format!("unknown or unconfigured model '{model}' on provider '{provider}'")
                }
                None => format!("unknown or unconfigured model '{model}'"),
            }
        };
        // In a path, these two are steps, even when they are encoded
        if matches!(model_id, "." | "..") {
            bail!(unknown());
        }

        let name = utf8_percent_encode(model_id, NOT_PLAIN);
        let path = format!("/internal/deployments/{name}");
        let mut req = self.control_plane.request(Method::GET, &path);

        if let Some(prov) = target_provider {
            req = req.query(&[("providerId", prov)]);
        }

        let answer = async { req.send().await?.error_for_status()?.bytes().await };
        let answer = answer.await.map_err(|err| {
            let what = if err.is_status() {
                unknown()
            } else {
                "failed querying Control Plane for deployment topology".to_string()
            };
            // Without the address, because that can hold a very long name
            Error::from(err.without_url()).context(what)
        })?;
        let topology: ResolvedDeploymentTopology =
            serde_json::from_slice(&answer).map_err(|err| {
                // Its own words can quote the credentials of a provider
                let (kind, line, column) = (err.classify(), err.line(), err.column());
                anyhow!("{kind:?} error at line {line}, column {column}")
                    .context("failed decoding deployment topology response")
            })?;

        // The Control Plane may still read a name in its own way. It takes U+FEFF for a space, for example,
        // and removes it. The limit of a deployment only holds if there is one name for it.
        let (model, provider) = (&topology.model.id, &topology.provider.id);
        if model != model_id || target_provider.is_some_and(|asked| asked != provider) {
            let answer = anyhow!("the answer was about '{model}' on provider '{provider}'");
            return Err(answer.context(unknown()));
        }
        Ok(topology)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_shown_on_one_line_and_not_at_any_length() {
        for ordinary in ["Qwen/Qwen3-4B", "qwen 3", "büro-mac", "模型"] {
            assert_eq!(shown(ordinary), ordinary);
        }
        assert_eq!(shown("a\nb\u{1b}[2J\u{feff}"), r"a\nb\u{1b}[2J\u{feff}");
        assert_eq!(shown(&"x".repeat(200)), "x".repeat(200));
        assert_eq!(shown(&"x".repeat(201)), format!("{}…", "x".repeat(200)));
    }
}
