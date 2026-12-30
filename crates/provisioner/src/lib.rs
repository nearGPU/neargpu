pub mod akash;
pub mod aws_client;
pub mod aws_ec2;
pub mod openstack;
pub mod prime_intellect;
pub mod runpod;
#[cfg(test)]
mod test_server;

use anyhow::Result;
use async_trait::async_trait;
use neargpu_protocol::{ProviderKind, ProviderRecord, WorkerBootstrapPayload};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnWorkerRequest {
    pub instance_type: String,
    pub vram_required_mb: u32,
    pub container_image: String,
    pub bootstrap: WorkerBootstrapPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceHandle {
    pub provider_kind: ProviderKind,
    pub instance_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Pending,
    Running,
    Terminated,
    Unknown,
}

#[async_trait]
pub trait ComputeProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle>;
    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState>;
    async fn terminate(&self, handle: &InstanceHandle) -> Result<()>;
}

fn resolve_api_key(record: &ProviderRecord, fallback_env: &str) -> String {
    record
        .credentials
        .as_ref()
        .and_then(|c| c.api_key.clone())
        .or_else(|| std::env::var(fallback_env).ok())
        .unwrap_or_default()
}

pub async fn build_provider_from_record(
    record: &ProviderRecord,
) -> Result<Box<dyn ComputeProvider>> {
    match record.kind {
        ProviderKind::AwsEc2 => {
            let p = aws_ec2::AwsEc2Provider::new_with_credentials(
                record.endpoint_url.clone(),
                record.region.clone(),
                record.credentials.as_ref(),
            )
            .await?;
            Ok(Box::new(p))
        }
        ProviderKind::Akash => Ok(Box::new(akash::AkashProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://console-api.akash.network".to_string()),
            resolve_api_key(record, "AKASH_CONSOLE_API_KEY"),
        ))),
        ProviderKind::Openstack => Ok(Box::new(openstack::OpenStackProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://compute.openstack.internal/v2.1".to_string()),
            resolve_api_key(record, "OS_AUTH_TOKEN"),
        ))),
        ProviderKind::PrimeIntellect => Ok(Box::new(prime_intellect::PrimeIntellectProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://api.primeintellect.ai/api/v1".to_string()),
            resolve_api_key(record, "PRIME_INTELLECT_API_KEY"),
        ))),
        ProviderKind::Runpod => Ok(Box::new(runpod::RunPodProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://api.runpod.io/v2".to_string()),
            resolve_api_key(record, "RUNPOD_API_KEY"),
        ))),
        ProviderKind::RemoteNode => Err(anyhow::anyhow!(
            "remote-node providers operate over /internal/tunnel WebSockets rather than ComputeProvider::spawn"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aws_ec2::{decode_bootstrap_from_user_data_bytes, render_cloud_init_script};
    use neargpu_protocol::{EngineKind, ModelEngineConfig, ProviderRuntimeCredentials};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn sample_bootstrap() -> WorkerBootstrapPayload {
        WorkerBootstrapPayload {
            deployment_id: "dep-1".to_string(),
            model_id: "qwen-coder".to_string(),
            s3_uri: "s3://weights/qwen.gguf".to_string(),
            s3_endpoint_url: Some("https://acct.r2.cloudflarestorage.com".to_string()),
            s3_region: "auto".to_string(),
            s3_access_key_id: Some("r2-id".to_string()),
            s3_secret_access_key: Some("r2-secret".to_string()),
            engine: EngineKind::LlamaServer,
            vram_required_mb: 24576,
            engine_config: ModelEngineConfig {
                context_length: 32768,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                speculative_decoding: None,
                extra_args: vec!["--no-mmap".to_string()],
            },
            lora_adapters: vec![],
            gang: None,
            gateway_control_url: "https://gw.example.com".to_string(),
            join_token: "join-uuid-1234".to_string(),
            cluster_token: Some("cluster-tok-xyz".to_string()),
        }
    }

    #[test]
    fn ec2_cloud_init_script_is_valid_bash_and_round_trips_bootstrap() {
        let bootstrap = sample_bootstrap();
        let script =
            render_cloud_init_script("ghcr.io/org/worker-cuda:latest", &bootstrap).unwrap();

        assert!(script.starts_with("#!/usr/bin/env bash\n"));
        assert!(script.contains(
            "docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON"
        ));

        let decoded = decode_bootstrap_from_user_data_bytes(script.as_bytes()).unwrap();
        assert_eq!(decoded, bootstrap);

        // Also ensure legacy raw JSON UserData still decodes cleanly
        let raw_json = serde_json::to_vec(&bootstrap).unwrap();
        let decoded_raw = decode_bootstrap_from_user_data_bytes(&raw_json).unwrap();
        assert_eq!(decoded_raw, bootstrap);
    }

    #[test]
    fn akash_sdl_requests_gpu_vram_and_exposes_zero_inbound_ports() {
        let provider = akash::AkashProvider::new(
            "https://console-api.akash.network".to_string(),
            "akash-key".to_string(),
        );
        let req = SpawnWorkerRequest {
            instance_type: "h100".to_string(),
            vram_required_mb: 24576,
            container_image: "ghcr.io/org/worker-cuda:latest".to_string(),
            bootstrap: sample_bootstrap(),
        };
        let sdl = provider.render_sdl(&req).unwrap();
        assert!(sdl.contains("ram: 24Gi"));
        assert!(sdl.contains("WORKER_USE_TUNNEL=1"));
        assert!(sdl.contains("WORKER_BOOTSTRAP_JSON="));
        assert!(!sdl.contains("expose:"));
    }

    #[tokio::test]
    async fn build_provider_dispatches_dedicated_runpod_driver_and_passes_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
                if let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers_str = String::from_utf8_lossy(&data[..hdr_end]);
                    let content_len = headers_str
                        .lines()
                        .find_map(|l| {
                            let lower = l.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if data.len() >= hdr_end + 4 + content_len {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&data).to_string()
        }

        let server_task = tokio::spawn(async move {
            // 1. Handle POST /pods
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("POST /pods "));
            assert!(
                req_str
                    .to_ascii_lowercase()
                    .contains("authorization: bearer rp_per_provider_secret")
            );
            let (_, body_part) = req_str.split_once("\r\n\r\n").unwrap();
            let parsed_body: serde_json::Value = serde_json::from_str(body_part).unwrap();
            assert_eq!(parsed_body["image"], "ghcr.io/org/worker-cuda:latest");
            assert_eq!(parsed_body["gpu"]["id"], "NVIDIA RTX A6000");
            assert_eq!(parsed_body["gpu"]["count"], 1);
            assert_eq!(parsed_body["disk"], 48);
            assert_eq!(parsed_body["env"]["WORKER_USE_TUNNEL"], "1");
            assert!(
                parsed_body["env"]["WORKER_BOOTSTRAP_JSON"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
            let resp_body = r#"{"id":"pod_abc123"}"#;
            let http_resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(http_resp.as_bytes()).await.unwrap();

            // 2. Handle GET /pods/pod_abc123
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("GET /pods/pod_abc123 "));
            let resp_body = r#"{"id":"pod_abc123","desiredStatus":"RUNNING"}"#;
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(http_resp.as_bytes()).await.unwrap();

            // 3. Handle DELETE /pods/pod_abc123
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("DELETE /pods/pod_abc123 "));
            let http_resp =
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(http_resp.as_bytes()).await.unwrap();
        });

        let record = ProviderRecord {
            id: "runpod-test".to_string(),
            name: "RunPod Test".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{addr}")),
            region: "eu-ro-1".to_string(),
            credentials: Some(ProviderRuntimeCredentials {
                api_key: Some("rp_per_provider_secret".to_string()),
                ..Default::default()
            }),
            s3_endpoint_url: None,
        };

        let provider = build_provider_from_record(&record).await.unwrap();
        assert_eq!(provider.kind(), ProviderKind::Runpod);

        let handle = provider
            .spawn(&SpawnWorkerRequest {
                instance_type: "NVIDIA RTX A6000".to_string(),
                vram_required_mb: 24576,
                container_image: "ghcr.io/org/worker-cuda:latest".to_string(),
                bootstrap: sample_bootstrap(),
            })
            .await
            .unwrap();
        assert_eq!(handle.instance_id, "pod_abc123");
        assert_eq!(handle.provider_kind, ProviderKind::Runpod);

        let state = provider.status(&handle).await.unwrap();
        assert_eq!(state, InstanceState::Running);

        provider.terminate(&handle).await.unwrap();
        server_task.await.unwrap();
    }
}
