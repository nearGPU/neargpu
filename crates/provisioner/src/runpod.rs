use crate::{ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::ProviderKind;
use serde_json::json;

/// Dedicated RunPod GPU Pod REST v1 Provider (`https://rest.runpod.io/v1`).
/// Provisions secure GPU container pods with `WORKER_BOOTSTRAP_JSON` injected and zero inbound ports.
pub struct RunPodProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl RunPodProvider {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }
}

#[async_trait]
impl ComputeProvider for RunPodProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Runpod
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle> {
        let bootstrap_str = serde_json::to_string(&req.bootstrap)?;
        let disk_gb = ((req.vram_required_mb as f64) / 1024.0 * 2.0)
            .ceil()
            .max(40.0) as u32;

        let body = json!({
            "name": format!("ngpu-{}-{}", req.bootstrap.model_id, req.bootstrap.deployment_id),
            "cloudType": "SECURE",
            "computeType": "GPU",
            "gpuCount": 1,
            "gpuTypeIds": [req.instance_type],
            "imageName": req.container_image,
            "containerDiskInGb": disk_gb,
            "ports": [],
            "env": {
                "WORKER_BOOTSTRAP_JSON": bootstrap_str
            }
        });

        let resp: serde_json::Value = self
            .http
            .post(format!("{}/pods", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("RunPod POST /pods failed")?
            .error_for_status()?
            .json()
            .await?;

        let id = resp
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("RunPod response missing pod id"))?
            .to_string();

        Ok(InstanceHandle {
            provider_kind: ProviderKind::Runpod,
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
            .get("desiredStatus")
            .or_else(|| resp.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN");

        Ok(match status {
            "CREATED" | "PROVISIONING" | "PENDING" => InstanceState::Pending,
            "RUNNING" => InstanceState::Running,
            "EXITED" | "TERMINATED" | "STOPPED" => InstanceState::Terminated,
            _ => InstanceState::Unknown,
        })
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<()> {
        self.http
            .delete(format!("{}/pods/{}", self.base_url, handle.instance_id))
            .bearer_auth(&self.api_key)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}
