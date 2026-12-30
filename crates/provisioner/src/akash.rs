use crate::{
    ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest, Termination, api_client,
    read_termination,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use neargpu_protocol::ProviderKind;
use serde::{Deserialize, Serialize};

/// Open-Source Decentralized GPU Provider (`akash-network/provider` - Go Apache-2.0).
/// Generates an Akash SDL v2.0 GPU deployment manifest and manages leases via the Akash Console REST API.
pub struct AkashProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl AkashProvider {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self {
            http: api_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }

    /// Generates a valid Akash SDL v2.0 YAML manifest for our `node-agent` GPU worker.
    /// Notice zero inbound ports are exposed (`expose: []`), because `node-agent` dials outbound!
    pub fn render_sdl(&self, req: &SpawnWorkerRequest) -> Result<String> {
        let bootstrap_json = serde_json::to_string(&req.bootstrap)?;
        let vram_gi = ((req.vram_required_mb as f64) / 1024.0).ceil().max(8.0) as u32;
        Ok(format!(
            r#"---
version: "2.0"
services:
  inference-worker:
    image: "{image}"
    env:
      - WORKER_USE_TUNNEL=1
      - WORKER_BOOTSTRAP_JSON={bootstrap_escaped}
profiles:
  compute:
    inference-worker:
      resources:
        cpu:
          units: 8
        memory:
          size: {ram_gi}Gi
        storage:
          - size: 64Gi
        gpu:
          units: 1
          attributes:
            vendor:
              nvidia:
                - ram: {vram_gi}Gi
  placement:
    dcloud:
      pricing:
        inference-worker:
          denom: uakt
          amount: 10000
deployment:
  inference-worker:
    dcloud:
      profile: inference-worker
      count: 1
"#,
            image = req.container_image,
            bootstrap_escaped = serde_json::to_string(&bootstrap_json)?,
            ram_gi = vram_gi * 2,
            vram_gi = vram_gi,
        ))
    }
}

#[derive(Serialize)]
struct CreateAkashDeploymentReq {
    sdl: String,
    deposit: f64,
}

#[derive(Deserialize)]
struct CreateAkashDeploymentResp {
    data: AkashDseqData,
}

#[derive(Deserialize)]
struct AkashDseqData {
    dseq: String,
}

#[async_trait]
impl ComputeProvider for AkashProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Akash
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle> {
        let sdl = self.render_sdl(req)?;
        let resp: CreateAkashDeploymentResp = self
            .http
            .post(format!("{}/v1/deployments", self.base_url))
            .header("x-api-key", &self.api_key)
            .json(&CreateAkashDeploymentReq { sdl, deposit: 5.0 })
            .send()
            .await
            .context("Akash Console API deployment creation failed")?
            .error_for_status()?
            .json()
            .await?;

        Ok(InstanceHandle {
            provider_kind: ProviderKind::Akash,
            instance_id: resp.data.dseq,
        })
    }

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState> {
        let resp: serde_json::Value = self
            .http
            .get(format!(
                "{}/v1/deployments/{}",
                self.base_url, handle.instance_id
            ))
            .header("x-api-key", &self.api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let state_str = resp
            .pointer("/data/deployment/state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        Ok(match state_str {
            "active" => InstanceState::Running,
            "closed" => InstanceState::Terminated,
            _ => InstanceState::Pending,
        })
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .http
            .delete(format!(
                "{}/v1/deployments/{}",
                self.base_url, handle.instance_id
            ))
            .header("x-api-key", &self.api_key)
            .send()
            .await?;
        read_termination(answer)
    }
}
