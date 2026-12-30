use crate::{
    ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest, Termination, api_client,
    read_termination,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::ProviderKind;
use serde_json::json;

/// Prime Intellect Aggregated Multi-Cloud GPU Pod REST Provider (`PrimeIntellect-ai`).
pub struct PrimeIntellectProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl PrimeIntellectProvider {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self {
            http: api_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }
}

#[async_trait]
impl ComputeProvider for PrimeIntellectProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::PrimeIntellect
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle> {
        let bootstrap_str = serde_json::to_string(&req.bootstrap)?;
        let body = json!({
            "pod": {
                "name": format!("inf-{}", req.bootstrap.model_id),
                "gpuType": req.instance_type,
                "gpuCount": 1,
                "image": req.container_image,
                "envVars": [
                    { "key": "WORKER_USE_TUNNEL", "value": "1" },
                    { "key": "WORKER_BOOTSTRAP_JSON", "value": bootstrap_str }
                ]
            }
        });

        let resp: serde_json::Value = self
            .http
            .post(format!("{}/pods/", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("Prime Intellect POST /pods/ failed")?
            .error_for_status()?
            .json()
            .await?;

        let id = resp
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Prime Intellect response missing pod id"))?
            .to_string();

        Ok(InstanceHandle {
            provider_kind: ProviderKind::PrimeIntellect,
            instance_id: id,
        })
    }

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState> {
        let resp: serde_json::Value = self
            .http
            .get(format!("{}/pods/{}", self.base_url, handle.instance_id))
            .bearer_auth(&self.api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let status = resp
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN");
        Ok(match status {
            "PROVISIONING" | "PENDING" => InstanceState::Pending,
            "ACTIVE" | "RUNNING" => InstanceState::Running,
            "TERMINATED" | "STOPPED" => InstanceState::Terminated,
            _ => InstanceState::Unknown,
        })
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .http
            .delete(format!("{}/pods/{}", self.base_url, handle.instance_id))
            .bearer_auth(&self.api_key)
            .send()
            .await?;
        read_termination(answer)
    }
}
