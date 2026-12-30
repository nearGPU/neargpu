use crate::{
    ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest, Termination, api_client,
    read_termination,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::ProviderKind;
use serde_json::json;

/// 100% Open-Source Cloud Stack Driver (OpenStack Nova / Ironic Compute API v2.1).
/// Compatible with sovereign & bare-metal GPU clouds (OVHcloud, Infomaniak, Chameleon, Genesis, private OpenStack).
pub struct OpenStackProvider {
    http: reqwest::Client,
    compute_endpoint: String,
    auth_token: String,
    image_ref: String,
}

impl OpenStackProvider {
    pub fn new(compute_endpoint: String, auth_token: String) -> Self {
        Self {
            http: api_client(),
            compute_endpoint: compute_endpoint.trim_end_matches('/').to_string(),
            auth_token,
            image_ref: std::env::var("OS_GPU_IMAGE_ID")
                .unwrap_or_else(|_| "ubuntu-24.04-cuda-node-agent".to_string()),
        }
    }
}

#[async_trait]
impl ComputeProvider for OpenStackProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Openstack
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle> {
        let user_data = BASE64.encode(serde_json::to_vec(&req.bootstrap)?);
        let body = json!({
            "server": {
                "name": format!("ngpu-{}-{}", req.bootstrap.model_id, &req.bootstrap.deployment_id),
                "imageRef": self.image_ref,
                "flavorRef": req.instance_type,
                "user_data": user_data,
                "metadata": {
                    "inference_managed": "true",
                    "deployment_id": req.bootstrap.deployment_id,
                    "model_id": req.bootstrap.model_id,
                }
            }
        });

        let resp: serde_json::Value = self
            .http
            .post(format!("{}/servers", self.compute_endpoint))
            .header("X-Auth-Token", &self.auth_token)
            .json(&body)
            .send()
            .await
            .context("OpenStack Nova POST /servers failed")?
            .error_for_status()?
            .json()
            .await?;

        let id = resp
            .pointer("/server/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("OpenStack Nova response missing server.id"))?
            .to_string();

        Ok(InstanceHandle {
            provider_kind: ProviderKind::Openstack,
            instance_id: id,
        })
    }

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState> {
        let resp: serde_json::Value = self
            .http
            .get(format!(
                "{}/servers/{}",
                self.compute_endpoint, handle.instance_id
            ))
            .header("X-Auth-Token", &self.auth_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let status = resp
            .pointer("/server/status")
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN");

        Ok(match status {
            "BUILD" => InstanceState::Pending,
            "ACTIVE" => InstanceState::Running,
            "DELETED" | "SHUTOFF" | "ERROR" => InstanceState::Terminated,
            _ => InstanceState::Unknown,
        })
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .http
            .delete(format!(
                "{}/servers/{}",
                self.compute_endpoint, handle.instance_id
            ))
            .header("X-Auth-Token", &self.auth_token)
            .send()
            .await?;
        read_termination(answer)
    }
}
