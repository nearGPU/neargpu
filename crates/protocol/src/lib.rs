use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    AwsEc2,
    Akash,
    Openstack,
    PrimeIntellect,
    Runpod,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EngineKind {
    LlamaServer,
    MistralRs,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelEngineConfig {
    pub context_length: u32,
    pub tool_call_grammar: bool,
    pub cache_reuse_tokens: u32,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRuntimeCredentials {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub aws_access_key_id: Option<String>,
    #[serde(default)]
    pub aws_secret_access_key: Option<String>,
    #[serde(default)]
    pub aws_session_token: Option<String>,
    #[serde(default)]
    pub s3_endpoint_url: Option<String>,
    #[serde(default)]
    pub s3_region: Option<String>,
    #[serde(default)]
    pub s3_access_key_id: Option<String>,
    #[serde(default)]
    pub s3_secret_access_key: Option<String>,
}

/// Payload encoded into EC2 `cloud-init` `UserData` (or container env `WORKER_BOOTSTRAP_JSON`)
/// when a `ComputeProvider` boots an ephemeral GPU worker node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerBootstrapPayload {
    pub deployment_id: String,
    pub model_id: String,
    pub s3_uri: String,
    pub s3_endpoint_url: Option<String>,
    pub s3_region: String,
    #[serde(default)]
    pub s3_access_key_id: Option<String>,
    #[serde(default)]
    pub s3_secret_access_key: Option<String>,
    pub engine: EngineKind,
    pub engine_config: ModelEngineConfig,
    pub gateway_control_url: String,
    pub join_token: String,
    #[serde(default)]
    pub cluster_token: Option<String>,
}

/// Sent by `node-agent` to `gateway` control plane once weights are loaded and the
/// local inference engine (`llama-server` / `mistral.rs`) passes `/health`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRegistrationRequest {
    pub worker_id: String,
    pub provider_instance_id: String,
    pub deployment_id: String,
    pub model_id: String,
    pub inference_base_url: String,
    pub join_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRegistrationResponse {
    pub accepted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHeartbeatRequest {
    pub worker_id: String,
    pub model_id: String,
    pub active_requests: u32,
}

/// Topology returned by Control Plane `GET /internal/deployments/:modelId`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDeploymentTopology {
    pub deployment: DeploymentRecord,
    pub model: ModelRecord,
    pub provider: ProviderRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentRecord {
    pub id: String,
    pub model_id: String,
    pub provider_id: String,
    pub instance_type: String,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub idle_timeout_sec: u64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecord {
    pub id: String,
    pub display_name: String,
    pub hf_repo: String,
    pub s3_uri: String,
    pub format: String,
    pub engine: EngineKind,
    pub vram_required_mb: u32,
    pub engine_config: ModelEngineConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRecord {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub endpoint_url: Option<String>,
    pub region: String,
    #[serde(default)]
    pub credentials: Option<ProviderRuntimeCredentials>,
    #[serde(default)]
    pub s3_endpoint_url: Option<String>,
}
