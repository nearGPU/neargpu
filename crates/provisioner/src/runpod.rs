use crate::{
    CREATE_ATTEMPTS, ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest,
    Termination, api_client, read_termination,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::ProviderKind;
use serde_json::json;
use std::time::Duration;
use tracing::warn;

/// Dedicated RunPod GPU Pod REST v2 Provider (`https://api.runpod.io/v2`).
/// Provisions secure GPU container pods with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL=1`
/// injected and zero inbound ports.
pub struct RunPodProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl RunPodProvider {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self {
            http: api_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }

    /// Creates a pod, or finds the one that an earlier call with the same key has created.
    async fn create_pod(
        &self,
        key: &str,
        body: &serde_json::Value,
    ) -> reqwest::Result<serde_json::Value> {
        self.http
            .post(format!("{}/pods", self.base_url))
            .bearer_auth(&self.api_key)
            .header("Idempotency-Key", key)
            .json(body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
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
            "image": req.container_image,
            "gpu": {
                "id": req.instance_type,
                "count": 1
            },
            "disk": disk_gb,
            // The worker exits with 0 once nobody needs it, and RunPod then deletes the pod. After
            // a failure, such as a download that broke off, it gets three more tries first.
            "restarts": {
                "policy": "ON_FAILURE",
                "max": 3,
                "terminateOnExit": true
            },
            "env": {
                "WORKER_BOOTSTRAP_JSON": bootstrap_str,
                "WORKER_USE_TUNNEL": "1"
            }
        });

        let mut attempt = 1;
        let pod = loop {
            let err = match self.create_pod(&req.worker_id, &body).await {
                Ok(pod) => break pod,
                Err(err) => err,
            };
            // Only a status from 400 to 499 says that there is no pod
            let refused = err.status().is_some_and(|status| status.is_client_error());
            if refused || attempt == CREATE_ATTEMPTS {
                return Err(err).context("RunPod POST /pods failed");
            }
            warn!(
                worker_id = %req.worker_id,
                attempt,
                error = %err,
                "RunPod gave no clear answer to a create call; repeating it"
            );
            tokio::time::sleep(Duration::from_secs(attempt.into())).await;
            attempt += 1;
        };

        let id = pod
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
