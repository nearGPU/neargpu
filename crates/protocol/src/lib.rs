use serde::{Deserialize, Serialize};

fn default_max_concurrent_per_worker() -> u32 {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    AwsEc2,
    Akash,
    Openstack,
    PrimeIntellect,
    Runpod,
    RemoteNode,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwsEc2 => "aws-ec2",
            Self::Akash => "akash",
            Self::Openstack => "openstack",
            Self::PrimeIntellect => "prime-intellect",
            Self::Runpod => "runpod",
            Self::RemoteNode => "remote-node",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EngineKind {
    LlamaServer,
    MistralRs,
    Mlx,
    Splash,
}

impl EngineKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LlamaServer => "llama-server",
            Self::MistralRs => "mistral-rs",
            Self::Mlx => "mlx",
            Self::Splash => "splash",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GangTransport {
    Jaccl,
    Ring,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GangPeerSpec {
    pub rank: u32,
    pub node_id: String,
    pub peer_addr: String,
    pub collective_port: u16,
    #[serde(default)]
    pub vram_mb: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdma_device: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GangBootstrapConfig {
    pub gang_id: String,
    pub world_size: u32,
    pub rank: u32,
    pub transport: GangTransport,
    pub coordinator_addr: String,
    pub peers: Vec<GangPeerSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SpeculativeDecodingMode {
    NgramMod,
    NgramSimple,
    NgramCache,
    DraftSimple,
    #[serde(rename = "draft-eagle3")]
    DraftEagle3,
    #[serde(rename = "draft-dflash2")]
    DraftDflash2,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SpeculativeDraftSampling {
    Greedy,
    Probabilistic,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpeculativeDecodingConfig {
    pub mode: SpeculativeDecodingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_match: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_model_s3_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_sampling: Option<SpeculativeDraftSampling>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelEngineConfig {
    pub context_length: u32,
    pub tool_call_grammar: bool,
    pub cache_reuse_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_decoding: Option<SpeculativeDecodingConfig>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLoraAdapter {
    pub id: String,
    pub s3_uri: String,
    pub scale: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AdaptationJobKind {
    ImatrixQuantize,
    Finetune,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AdaptationJobParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epochs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_requantize: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AdaptationJobSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub kind: AdaptationJobKind,
    pub base_s3_uri: String,
    pub dataset_s3_uri: String,
    pub output_s3_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_quant: Option<String>,
    #[serde(default)]
    pub params: AdaptationJobParams,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_access_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3_secret_access_key: Option<String>,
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    #[serde(default)]
    pub vram_required_mb: u32,
    pub engine_config: ModelEngineConfig,
    #[serde(default)]
    pub lora_adapters: Vec<ResolvedLoraAdapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gang: Option<GangBootstrapConfig>,
    pub gateway_control_url: String,
    pub join_token: String,
    /// The worker's ID on a rented machine. The gateway chooses it, so that it can record the machine
    /// before the worker joins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// After how many seconds without requests the gateway deletes the machine. A worker that has no
    /// connection to the gateway ends by itself after the same time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_sec: Option<u64>,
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

/// Sent by the worker of a rented machine before it exits, if it could not fetch its model or start its
/// engine. The provider may start it again on the same machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeStartFailedRequest {
    /// The one with which the worker would have registered
    pub join_token: String,
    /// What has gone wrong, in at most 2,000 characters
    pub reason: String,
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
    #[serde(default)]
    pub fallback_providers: Vec<ProviderRecord>,
    #[serde(default)]
    pub lora_adapters: Vec<ResolvedLoraAdapter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentRecord {
    pub id: String,
    pub model_id: String,
    pub provider_id: String,
    #[serde(default)]
    pub fallback_provider_ids: Vec<String>,
    pub instance_type: String,
    /// What to order when a provider refuses `instance_type`, in this order
    #[serde(default)]
    pub fallback_instance_types: Vec<String>,
    pub min_replicas: u32,
    pub max_replicas: u32,
    #[serde(default = "default_max_concurrent_per_worker")]
    pub max_concurrent_per_worker: u32,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedWorkerLease {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    pub model_id: String,
    pub provider_id: String,
    pub provider_instance_id: String,
    /// Empty until the worker has joined.
    pub inference_base_url: String,
    /// SHA-256 of the token with which the machine's worker identifies itself, as 64 hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_token_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineKind>,
    pub idle_timeout_sec: u64,
    /// Only in the Control Plane's answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderRecord>,
}

/// Frames sent from `neargpu-node-agent` to `crates/gateway` over `/internal/tunnel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum NodeToGatewayFrame {
    #[serde(rename_all = "camelCase")]
    StandbyHello {
        node_id: String,
        hostname: String,
        vram_mb: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_addr: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rdma_device: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    EphemeralHello {
        registration: NodeRegistrationRequest,
    },
    #[serde(rename_all = "camelCase")]
    EngineReady {
        request_id: String,
        worker_id: String,
        model_id: String,
    },
    #[serde(rename_all = "camelCase")]
    EngineError { request_id: String, message: String },
    #[serde(rename_all = "camelCase")]
    EngineStopped {
        request_id: String,
        worker_id: String,
    },
    /// The engine of a standby node ended without a `StopEngine`, or a cloud worker is about to end.
    #[serde(rename_all = "camelCase")]
    EngineExited { worker_id: String, message: String },
    #[serde(rename_all = "camelCase")]
    HttpResponseHead {
        stream_id: String,
        status: u16,
        content_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    HttpResponseChunk {
        stream_id: String,
        chunk_b64: String,
    },
    #[serde(rename_all = "camelCase")]
    HttpResponseEnd {
        stream_id: String,
        #[serde(default)]
        error: Option<String>,
    },
}

/// Frames sent from `crates/gateway` to `neargpu-node-agent` over `/internal/tunnel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum GatewayToNodeFrame {
    #[serde(rename_all = "camelCase")]
    SpawnEngine {
        request_id: String,
        worker_id: String,
        bootstrap: Box<WorkerBootstrapPayload>,
    },
    #[serde(rename_all = "camelCase")]
    StopEngine {
        request_id: String,
        worker_id: String,
    },
    #[serde(rename_all = "camelCase")]
    HttpRequest {
        stream_id: String,
        path: String,
        headers: Vec<(String, String)>,
        body_b64: String,
    },
    #[serde(rename_all = "camelCase")]
    CancelHttpRequest { stream_id: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_kind_of_provider_has_the_same_name_in_a_text_as_in_json() {
        for kind in [
            ProviderKind::AwsEc2,
            ProviderKind::Akash,
            ProviderKind::Openstack,
            ProviderKind::PrimeIntellect,
            ProviderKind::Runpod,
            ProviderKind::RemoteNode,
        ] {
            assert_eq!(json!(kind), kind.as_str());
        }
    }

    #[test]
    fn a_deployment_from_an_older_control_plane_has_no_fallback_instance_types() {
        let mut deployment = json!({
            "id": "dep", "modelId": "qwen", "providerId": "runpod", "instanceType": "NVIDIA L40S",
            "minReplicas": 0, "maxReplicas": 1, "idleTimeoutSec": 600, "status": "ready",
        });
        let fallbacks = |deployment: &serde_json::Value| {
            let record: DeploymentRecord = serde_json::from_value(deployment.clone()).unwrap();
            record.fallback_instance_types
        };
        assert!(fallbacks(&deployment).is_empty());
        deployment["fallbackInstanceTypes"] = json!(["NVIDIA RTX A6000", "g6.xlarge"]);
        assert_eq!(fallbacks(&deployment), ["NVIDIA RTX A6000", "g6.xlarge"]);
    }

    #[test]
    fn deserializes_control_plane_speculative_lora_and_adaptation_job_json() {
        let cfg_json = r#"{
            "contextLength": 32768,
            "toolCallGrammar": true,
            "cacheReuseTokens": 256,
            "speculativeDecoding": {
                "mode": "draft-eagle3",
                "nMax": 16,
                "draftModelS3Uri": "s3://inference-weights/draft.gguf"
            }
        }"#;
        let cfg: ModelEngineConfig = serde_json::from_str(cfg_json).unwrap();
        let spec = cfg.speculative_decoding.as_ref().unwrap();
        assert_eq!(spec.mode, SpeculativeDecodingMode::DraftEagle3);
        assert_eq!(spec.n_max, Some(16));
        assert_eq!(
            spec.draft_model_s3_uri.as_deref(),
            Some("s3://inference-weights/draft.gguf")
        );

        let job_json = r#"{
            "id": "job-1",
            "kind": "imatrix-quantize",
            "baseS3Uri": "s3://inference-weights/base.gguf",
            "datasetS3Uri": "s3://inference-weights/calib.txt",
            "outputS3Uri": "s3://inference-weights/out.gguf",
            "targetQuant": "Q4_K_M",
            "params": { "chunks": 8, "allowRequantize": true }
        }"#;
        let job: AdaptationJobSpec = serde_json::from_str(job_json).unwrap();
        assert_eq!(job.kind, AdaptationJobKind::ImatrixQuantize);
        assert_eq!(job.target_quant.as_deref(), Some("Q4_K_M"));
        assert_eq!(job.params.chunks, Some(8));
        assert_eq!(job.params.allow_requantize, Some(true));

        let legacy_hello: NodeToGatewayFrame = serde_json::from_str(
            r#"{"type":"standbyHello","nodeId":"mac-0","hostname":"mac-0.local","vramMb":65536}"#,
        )
        .unwrap();
        match legacy_hello {
            NodeToGatewayFrame::StandbyHello {
                node_id,
                peer_addr,
                rdma_device,
                ..
            } => {
                assert_eq!(node_id, "mac-0");
                assert_eq!(peer_addr, None);
                assert_eq!(rdma_device, None);
            }
            _ => panic!("expected StandbyHello"),
        }

        let gang_cfg = GangBootstrapConfig {
            gang_id: "wrk-gang-1".to_string(),
            world_size: 2,
            rank: 0,
            transport: GangTransport::Jaccl,
            coordinator_addr: "169.254.10.1:34100".to_string(),
            peers: vec![
                GangPeerSpec {
                    rank: 0,
                    node_id: "mac-0".to_string(),
                    peer_addr: "169.254.10.1".to_string(),
                    collective_port: 34100,
                    vram_mb: 65536,
                    rdma_device: Some("rdma_en2".to_string()),
                },
                GangPeerSpec {
                    rank: 1,
                    node_id: "mac-1".to_string(),
                    peer_addr: "169.254.10.2".to_string(),
                    collective_port: 34101,
                    vram_mb: 65536,
                    rdma_device: Some("rdma_en2".to_string()),
                },
            ],
        };
        let gang_json = serde_json::to_string(&gang_cfg).unwrap();
        let round_trip: GangBootstrapConfig = serde_json::from_str(&gang_json).unwrap();
        assert_eq!(round_trip, gang_cfg);

        let dflash_json = r#"{
            "contextLength": 65536,
            "toolCallGrammar": true,
            "cacheReuseTokens": 256,
            "speculativeDecoding": {
                "mode": "draft-dflash2",
                "nMax": 7,
                "draftModelS3Uri": "s3://inference-weights/dflash2.gguf",
                "draftSampling": "probabilistic"
            }
        }"#;
        let dflash_cfg: ModelEngineConfig = serde_json::from_str(dflash_json).unwrap();
        let dflash_spec = dflash_cfg.speculative_decoding.unwrap();
        assert_eq!(dflash_spec.mode, SpeculativeDecodingMode::DraftDflash2);
        assert_eq!(dflash_spec.n_max, Some(7));
        assert_eq!(
            dflash_spec.draft_sampling,
            Some(SpeculativeDraftSampling::Probabilistic)
        );

        let splash_json = serde_json::to_string(&EngineKind::Splash).unwrap();
        assert_eq!(splash_json, "\"splash\"");
        assert_eq!(EngineKind::Splash.as_str(), "splash");
        assert_eq!(EngineKind::LlamaServer.as_str(), "llama-server");
        assert_eq!(EngineKind::MistralRs.as_str(), "mistral-rs");
        assert_eq!(EngineKind::Mlx.as_str(), "mlx");
        let parsed_splash: EngineKind = serde_json::from_str(&splash_json).unwrap();
        assert_eq!(parsed_splash, EngineKind::Splash);

        // Verify HttpResponseHead backwards-compatibility without `server` and with `server`
        let legacy_head: NodeToGatewayFrame = serde_json::from_str(
            r#"{"type":"httpResponseHead","streamId":"s-1","status":200,"contentType":"text/event-stream"}"#,
        )
        .unwrap();
        match legacy_head {
            NodeToGatewayFrame::HttpResponseHead { server, .. } => assert_eq!(server, None),
            _ => panic!("expected HttpResponseHead"),
        }
        let server_head = NodeToGatewayFrame::HttpResponseHead {
            stream_id: "s-2".to_string(),
            status: 200,
            content_type: "text/event-stream".to_string(),
            server: Some("splash/0.4.2".to_string()),
        };
        let server_head_raw = serde_json::to_string(&server_head).unwrap();
        assert!(server_head_raw.contains(r#""server":"splash/0.4.2""#));

        let cancel_frame = GatewayToNodeFrame::CancelHttpRequest {
            stream_id: "stream-99".to_string(),
        };
        let cancel_raw = serde_json::to_string(&cancel_frame).unwrap();
        assert_eq!(
            cancel_raw,
            r#"{"type":"cancelHttpRequest","streamId":"stream-99"}"#
        );
        match serde_json::from_str::<GatewayToNodeFrame>(&cancel_raw).unwrap() {
            GatewayToNodeFrame::CancelHttpRequest { stream_id } => {
                assert_eq!(stream_id, "stream-99");
            }
            _ => panic!("expected CancelHttpRequest"),
        }

        // Verify workspace serde_json `preserve_order` retains exact client JSON object key order
        let ordered_raw = r#"{"zebra":1,"alpha":2,"tools":[{"function":{"parameters":{"z_arg":{},"a_arg":{}}}}]}"#;
        let ordered_val: serde_json::Value = serde_json::from_str(ordered_raw).unwrap();
        assert_eq!(serde_json::to_string(&ordered_val).unwrap(), ordered_raw);
    }
}
