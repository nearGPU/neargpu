#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod engine;
pub mod jobs;
#[cfg(test)]
mod redirect_tests;
mod s3_sync;
pub mod tunnel;

use anyhow::{Context, Result, anyhow};
use engine::{Audience, GangRingWorkerSpec, build_engine_backend, run_gang_ring_worker};
use jobs::{AdaptationRuntimeOptions, execute_adaptation_job, load_job_spec_from_arg};
use neargpu_protocol::{
    NodeHeartbeatRequest, NodeRegistrationRequest, NodeStartFailedRequest,
    ProviderRuntimeCredentials, WorkerBootstrapPayload,
};
use neargpu_provisioner::successful;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tracing::{info, warn};
use tunnel::{
    RealS3EngineSpawner, SpawnedLocalEngine, StandbyTunnelConfig, gateway_http_client,
    run_ephemeral_worker_tunnel, run_standby_daemon,
};
use uuid::Uuid;

/// How long the worker waits for the Gateway to take the reason of a failed start.
const REPORT_LIMIT: Duration = Duration::from_secs(10);

/// How many characters of this reason the worker sends. The Gateway takes 16 KiB, so they always fit.
const LONGEST_REASON: usize = 2000;

pub fn build_s3_credentials_override(
    bootstrap: &WorkerBootstrapPayload,
) -> Option<ProviderRuntimeCredentials> {
    match (&bootstrap.s3_access_key_id, &bootstrap.s3_secret_access_key) {
        (Some(id), Some(secret)) => Some(ProviderRuntimeCredentials {
            s3_access_key_id: Some(id.clone()),
            s3_secret_access_key: Some(secret.clone()),
            s3_endpoint_url: bootstrap.s3_endpoint_url.clone(),
            s3_region: Some(bootstrap.s3_region.clone()),
            ..Default::default()
        }),
        _ => None,
    }
}

/// Where the files of a model are on this machine.
struct ModelFiles {
    weights_path: PathBuf,
    draft_weights_path: Option<PathBuf>,
    lora_mounts: Vec<(PathBuf, f64)>,
}

async fn sync_model_files(
    bootstrap: &WorkerBootstrapPayload,
    cache_dir: &Path,
) -> Result<ModelFiles> {
    let runtime_s3_creds = build_s3_credentials_override(bootstrap);
    let overflow_fetch = s3_sync::OverflowFetchConfig {
        gateway_control_url: Some(bootstrap.gateway_control_url.clone()),
        cluster_token: bootstrap.cluster_token.clone(),
    };
    let weights_path = s3_sync::ensure_weights_from_s3_with_overflow(
        &bootstrap.s3_uri,
        bootstrap.s3_endpoint_url.clone(),
        bootstrap.s3_region.clone(),
        runtime_s3_creds.as_ref(),
        cache_dir,
        Some(&overflow_fetch),
    )
    .await?;

    let draft_weights_path = match bootstrap
        .engine_config
        .speculative_decoding
        .as_ref()
        .and_then(|spec| spec.draft_model_s3_uri.as_deref())
    {
        Some(draft_uri) => Some(
            s3_sync::ensure_weights_from_s3_with_overflow(
                draft_uri,
                bootstrap.s3_endpoint_url.clone(),
                bootstrap.s3_region.clone(),
                runtime_s3_creds.as_ref(),
                cache_dir,
                Some(&overflow_fetch),
            )
            .await
            .context("failed syncing speculative draft model weights from S3")?,
        ),
        None => None,
    };

    let mut lora_mounts = Vec::with_capacity(bootstrap.lora_adapters.len());
    for adapter in &bootstrap.lora_adapters {
        let local_lora = s3_sync::ensure_weights_from_s3_with_overflow(
            &adapter.s3_uri,
            bootstrap.s3_endpoint_url.clone(),
            bootstrap.s3_region.clone(),
            runtime_s3_creds.as_ref(),
            cache_dir,
            Some(&overflow_fetch),
        )
        .await
        .with_context(|| format!("failed syncing LoRA adapter '{}'", adapter.id))?;
        lora_mounts.push((local_lora, adapter.scale));
    }

    Ok(ModelFiles {
        weights_path,
        draft_weights_path,
        lora_mounts,
    })
}

/// Fetches a model and starts its engine. `audience` gets to read why, if that fails.
pub async fn sync_and_start_engine(
    bootstrap: &WorkerBootstrapPayload,
    cache_dir: &Path,
    audience: Audience,
) -> Result<engine::RunningEngine> {
    // The download has a task of its own, which goes on when the start is given up. Otherwise a
    // model that takes longer to download than the Gateway waits would start from zero every time.
    let download = {
        let (bootstrap, cache_dir) = (bootstrap.clone(), cache_dir.to_path_buf());
        tokio::spawn(async move {
            let synced = sync_model_files(&bootstrap, &cache_dir).await;
            if let Err(err) = &synced {
                warn!(model_id = %bootstrap.model_id, "could not fetch the model: {err:#}");
            }
            synced
        })
    };
    let files = download.await??;

    let backend = build_engine_backend(&bootstrap.engine, audience);
    backend
        .start(
            &bootstrap.model_id,
            &files.weights_path,
            bootstrap.vram_required_mb,
            &bootstrap.engine_config,
            files.draft_weights_path.as_deref(),
            &files.lora_mounts,
            bootstrap.gang.as_ref(),
            cache_dir,
        )
        .await
}

pub fn parse_standby_cli_args(
    args: &[String],
    mut cfg: StandbyTunnelConfig,
) -> Result<StandbyTunnelConfig> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--gateway-url" if i + 1 < args.len() => {
                cfg.gateway_url = args[i + 1].clone();
                i += 2;
            }
            "--cluster-token" if i + 1 < args.len() => {
                cfg.cluster_token = Some(args[i + 1].clone());
                i += 2;
            }
            "--node-id" if i + 1 < args.len() => {
                cfg.node_id = args[i + 1].clone();
                i += 2;
            }
            "--vram-mb" if i + 1 < args.len() => {
                cfg.vram_mb = args[i + 1].parse().context("invalid --vram-mb integer")?;
                i += 2;
            }
            "--peer-addr" if i + 1 < args.len() => {
                let val = args[i + 1].trim().to_string();
                cfg.peer_addr = if val.is_empty() { None } else { Some(val) };
                i += 2;
            }
            "--rdma-device" if i + 1 < args.len() => {
                let val = args[i + 1].trim().to_string();
                cfg.rdma_device = if val.is_empty() { None } else { Some(val) };
                i += 2;
            }
            "--once" => {
                cfg.connect_once = true;
                i += 1;
            }
            other => return Err(anyhow!("unknown standby flag '{other}'")),
        }
    }
    Ok(cfg)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("seed-s3") {
        let local_path = args
            .get(2)
            .ok_or_else(|| anyhow!("usage: neargpu-node-agent seed-s3 <local_file> <s3_uri>"))?;
        let s3_uri = args
            .get(3)
            .ok_or_else(|| anyhow!("usage: neargpu-node-agent seed-s3 <local_file> <s3_uri>"))?;
        let endpoint = std::env::var("AWS_ENDPOINT_URL").ok();
        let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
        return s3_sync::seed_file_to_s3(&PathBuf::from(local_path), s3_uri, endpoint, region)
            .await;
    }

    if args.get(1).map(|s| s.as_str()) == Some("run-job") {
        let spec_arg = match args.get(2).map(|s| s.as_str()) {
            Some("--file") => args.get(3).ok_or_else(|| {
                anyhow!("usage: neargpu-node-agent run-job [--file] <job_json_or_path>")
            })?,
            Some(v) => v,
            None => {
                return Err(anyhow!(
                    "usage: neargpu-node-agent run-job [--file] <job_json_or_path>"
                ));
            }
        };
        let spec = load_job_spec_from_arg(spec_arg).await?;
        let opts = AdaptationRuntimeOptions::from_env();
        return execute_adaptation_job(&spec, &opts).await;
    }

    if args.get(1).map(|s| s.as_str()) == Some("gang-ring-worker") {
        let spec_path = args
            .get(2)
            .ok_or_else(|| anyhow!("usage: neargpu-node-agent gang-ring-worker <spec.json>"))?;
        let raw = tokio::fs::read(spec_path)
            .await
            .with_context(|| format!("failed reading gang-ring-worker spec '{spec_path}'"))?;
        let spec: GangRingWorkerSpec =
            serde_json::from_slice(&raw).context("invalid gang-ring-worker spec JSON")?;
        return run_gang_ring_worker(&spec).await;
    }

    if args.get(1).map(|s| s.as_str()) == Some("standby") {
        let gateway_url = std::env::var("GATEWAY_CONTROL_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
        let cluster_token = std::env::var("GATEWAY_CLUSTER_TOKEN").ok();
        let default_node_id = std::env::var("NODE_ID")
            .unwrap_or_else(|_| format!("standby-{}", &Uuid::new_v4().to_string()[..8]));
        let vram_mb = std::env::var("NODE_VRAM_MB")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(32768);
        let peer_addr = std::env::var("NODE_PEER_ADDR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let rdma_device = std::env::var("NODE_RDMA_DEVICE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let connect_once = std::env::var("STANDBY_CONNECT_ONCE").as_deref() == Ok("1");

        let mut cfg = parse_standby_cli_args(
            &args[2..],
            StandbyTunnelConfig {
                gateway_url,
                cluster_token,
                node_id: default_node_id,
                hostname: String::new(),
                vram_mb,
                peer_addr,
                rdma_device,
                connect_once,
            },
        )?;
        cfg.hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| cfg.node_id.clone());

        let cache_dir = PathBuf::from(
            std::env::var("WORKER_CACHE_DIR").unwrap_or_else(|_| ".data/worker-cache".to_string()),
        );
        let spawner = Arc::new(RealS3EngineSpawner { cache_dir });
        return run_standby_daemon(cfg, spawner).await;
    }

    let bootstrap_raw =
        std::env::var("WORKER_BOOTSTRAP_JSON").context("missing WORKER_BOOTSTRAP_JSON env var")?;
    let bootstrap: WorkerBootstrapPayload =
        serde_json::from_str(&bootstrap_raw).context("invalid WORKER_BOOTSTRAP_JSON")?;
    let provider_instance_id = std::env::var("PROVIDER_INSTANCE_ID")
        .unwrap_or_else(|_| format!("local-{}", Uuid::new_v4()));
    let worker_id = bootstrap
        .worker_id
        .clone()
        .unwrap_or_else(|| format!("wrk-{}", Uuid::new_v4()));

    let cache_dir = PathBuf::from(
        std::env::var("WORKER_CACHE_DIR").unwrap_or_else(|_| ".data/worker-cache".to_string()),
    );

    // Listen before there is an engine. Without a listener SIGTERM ends this process on the spot,
    // and an engine that is still loading stays behind.
    let shutdown = tunnel::wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    // 1. Pull base/draft/LoRA weights from S3 and boot local inference engine (`llama-server`, `splash`, `mistral.rs`, or `mlx`)
    let started = tokio::select! {
        biased;
        _ = &mut shutdown => {
            info!(worker_id = %worker_id, "received shutdown signal while starting the engine");
            return Ok(());
        }
        started = sync_and_start_engine(&bootstrap, &cache_dir, Audience::Operator) => started,
    };
    let running = match started {
        Ok(running) => running,
        Err(err) => {
            tokio::select! {
                _ = &mut shutdown => {}
                () = report_failed_start(&bootstrap, &err) => {}
            }
            // With `return`, the worker would wait for the lookup of a name that nobody answers
            eprintln!("Error: {err:?}");
            std::process::exit(1);
        }
    };
    let mut spawned = SpawnedLocalEngine::from_running(running);

    // Optional zero-inbound-port reverse WebSocket tunnel mode (`WORKER_USE_TUNNEL=1`)
    if std::env::var("WORKER_USE_TUNNEL").as_deref() == Ok("1") {
        let registration = NodeRegistrationRequest {
            worker_id: worker_id.clone(),
            provider_instance_id: provider_instance_id.clone(),
            deployment_id: bootstrap.deployment_id.clone(),
            model_id: bootstrap.model_id.clone(),
            inference_base_url: format!("tunnel://{worker_id}"),
            join_token: bootstrap.join_token.clone(),
        };
        // An older Gateway does not say how long its deployments may be idle
        let idle_timeout = Duration::from_secs(bootstrap.idle_timeout_sec.unwrap_or(600));
        return run_ephemeral_worker_tunnel(
            &bootstrap.gateway_control_url,
            bootstrap.cluster_token.as_deref(),
            registration,
            idle_timeout,
            spawned,
            shutdown,
        )
        .await;
    }

    // 3. Register outbound with Rust Gateway control plane (sending `x-cluster-token` when configured)
    let gateway = GatewayClient::new(
        &bootstrap.gateway_control_url,
        bootstrap.cluster_token.clone(),
    )?;
    let registration = NodeRegistrationRequest {
        worker_id: worker_id.clone(),
        provider_instance_id: provider_instance_id.clone(),
        deployment_id: bootstrap.deployment_id.clone(),
        model_id: bootstrap.model_id.clone(),
        inference_base_url: spawned.base_url.clone(),
        join_token: bootstrap.join_token.clone(),
    };
    gateway.register(&registration).await?;

    info!(
        worker_id = %worker_id,
        instance_id = %provider_instance_id,
        model_id = %bootstrap.model_id,
        inference_base_url = %spawned.base_url,
        "registered READY worker with gateway"
    );

    // 4. Heartbeat until SIGINT/SIGTERM or child engine exits
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!(worker_id = %worker_id, "received shutdown signal, gracefully stopping engine");
                spawned.stop().await;
                break;
            }
            status = async {
                spawned
                    .child
                    .as_mut()
                    .expect("active engine child process")
                    .wait()
                    .await
            } => {
                warn!(worker_id = %worker_id, ?status, "inference engine exited");
                spawned.child = None;
                spawned.stop().await;
                break;
            }
            _ = interval.tick() => {
                let heartbeat = NodeHeartbeatRequest {
                    worker_id: worker_id.clone(),
                    model_id: bootstrap.model_id.clone(),
                    active_requests: 0,
                };
                let request = gateway.post("/internal/nodes/heartbeat");
                let _ = request.json(&heartbeat).send().await;
            }
        }
    }

    Ok(())
}

/// Tells the Gateway why a rented worker could not start. The worker ends in any case, so this only logs
/// what goes wrong.
async fn report_failed_start(bootstrap: &WorkerBootstrapPayload, err: &anyhow::Error) {
    let token = bootstrap.cluster_token.clone();
    let reported = match GatewayClient::new(&bootstrap.gateway_control_url, token) {
        Ok(gateway) => {
            gateway
                .report(&failed_start(&bootstrap.join_token, err))
                .await
        }
        Err(err) => Err(err),
    };
    if let Err(err) = reported {
        warn!("could not tell the Gateway why the start has failed: {err:#}");
    }
}

fn failed_start(join_token: &str, err: &anyhow::Error) -> NodeStartFailedRequest {
    let reason = format!("{err:#}");
    NodeStartFailedRequest {
        join_token: join_token.to_string(),
        reason: reason.chars().take(LONGEST_REASON).collect(),
    }
}

/// What a worker tells the Gateway outside of a tunnel.
struct GatewayClient {
    http: reqwest::Client,
    url: String,
    cluster_token: Option<String>,
}

impl GatewayClient {
    fn new(url: &str, cluster_token: Option<String>) -> Result<Self> {
        Ok(Self {
            http: gateway_http_client().build()?,
            url: url.trim_end_matches('/').to_string(),
            cluster_token,
        })
    }

    /// A request with the cluster token, if there is one. `path` begins with a slash.
    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        let request = self.http.post(format!("{}{path}", self.url));
        match &self.cluster_token {
            Some(token) => request.header("x-cluster-token", token),
            None => request,
        }
    }

    async fn register(&self, registration: &NodeRegistrationRequest) -> Result<()> {
        let request = self.post("/internal/nodes/register").json(registration);
        let answer = request.send().await;
        let answer = answer.context("failed registering worker with gateway")?;
        successful(answer).context("gateway rejected worker registration")?;
        Ok(())
    }

    async fn report(&self, failure: &NodeStartFailedRequest) -> Result<()> {
        let request = self.post("/internal/nodes/start-failed").json(failure);
        successful(request.timeout(REPORT_LIMIT).send().await?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neargpu_protocol::{EngineKind, ModelEngineConfig};

    #[test]
    fn a_report_about_a_failed_start_names_every_cause_and_always_fits() {
        let report = failed_start("token-1", &anyhow!("the cause").context("the effect"));
        assert_eq!(report.join_token, "token-1");
        assert_eq!(report.reason, "the effect: the cause");
        for character in ["x", "\"", "\u{1}", "😀"] {
            let report = failed_start("token-1", &anyhow!(character.repeat(20_000)));
            assert_eq!(report.reason, character.repeat(2000));
            let length = serde_json::to_vec(&report).unwrap().len();
            assert!(length < 16 * 1024, "{character:?}: {length} bytes");
        }
    }

    #[test]
    fn builds_s3_credentials_override_when_bootstrap_contains_keys() {
        let mut bootstrap = WorkerBootstrapPayload {
            deployment_id: "dep-r2".to_string(),
            model_id: "qwen".to_string(),
            s3_uri: "s3://weights/qwen.gguf".to_string(),
            s3_endpoint_url: Some("https://acct.r2.cloudflarestorage.com".to_string()),
            s3_region: "auto".to_string(),
            s3_access_key_id: Some("r2-id".to_string()),
            s3_secret_access_key: Some("r2-sec".to_string()),
            engine: EngineKind::LlamaServer,
            vram_required_mb: 4096,
            engine_config: ModelEngineConfig {
                context_length: 32768,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                speculative_decoding: None,
                extra_args: vec![],
            },
            lora_adapters: vec![],
            gang: None,
            gateway_control_url: "https://gw.example.com".to_string(),
            join_token: "tok-1".to_string(),
            worker_id: None,
            idle_timeout_sec: None,
            cluster_token: Some("cluster-1".to_string()),
        };

        let creds = build_s3_credentials_override(&bootstrap).unwrap();
        assert_eq!(creds.s3_access_key_id.as_deref(), Some("r2-id"));
        assert_eq!(creds.s3_secret_access_key.as_deref(), Some("r2-sec"));

        bootstrap.s3_access_key_id = None;
        assert!(build_s3_credentials_override(&bootstrap).is_none());
    }

    #[test]
    fn normalizes_http_and_https_gateway_urls_to_ws_tunnel_endpoints() {
        use crate::tunnel::normalize_tunnel_ws_url;
        assert_eq!(
            normalize_tunnel_ws_url("http://127.0.0.1:8080/"),
            "ws://127.0.0.1:8080/internal/tunnel"
        );
        assert_eq!(
            normalize_tunnel_ws_url("https://gw.example.com"),
            "wss://gw.example.com/internal/tunnel"
        );
        assert_eq!(
            normalize_tunnel_ws_url("wss://gw.example.com/internal/tunnel"),
            "wss://gw.example.com/internal/tunnel"
        );
    }

    #[tokio::test]
    async fn parses_standby_interconnect_flags_and_advertises_peer_addr_and_rdma_device_in_hello() {
        use crate::tunnel::LocalEngineSpawner;
        use async_trait::async_trait;
        use futures_util::{SinkExt, StreamExt};
        use neargpu_protocol::NodeToGatewayFrame;
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        struct NoopSpawner;
        #[async_trait]
        impl LocalEngineSpawner for NoopSpawner {
            async fn spawn_engine(
                &self,
                _bootstrap: &WorkerBootstrapPayload,
            ) -> Result<SpawnedLocalEngine> {
                Ok(SpawnedLocalEngine {
                    base_url: "gang-follower://rank-1".to_string(),
                    child: None,
                    companion_child: None,
                    soft_release_on_stop: false,
                    stderr_tail: None,
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (hello_tx, hello_rx) = tokio::sync::oneshot::channel::<NodeToGatewayFrame>();
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            if let Some(Ok(Message::Text(txt))) = stream.next().await {
                let frame: NodeToGatewayFrame = serde_json::from_str(&txt).unwrap();
                let _ = hello_tx.send(frame);
            }
            let _ = sink.send(Message::Close(None)).await;
        });

        let raw_args: Vec<String> = vec![
            "--gateway-url",
            &format!("http://{addr}"),
            "--node-id",
            "mac-studio-tb5",
            "--vram-mb",
            "131072",
            "--peer-addr",
            "169.254.10.1",
            "--rdma-device",
            "rdma_en2",
            "--once",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();

        let mut cfg = parse_standby_cli_args(
            &raw_args,
            StandbyTunnelConfig {
                gateway_url: "http://127.0.0.1:8080".to_string(),
                cluster_token: None,
                node_id: "default".to_string(),
                hostname: "mac-studio-tb5.local".to_string(),
                vram_mb: 32768,
                peer_addr: None,
                rdma_device: None,
                connect_once: false,
            },
        )
        .unwrap();
        cfg.hostname = "mac-studio-tb5.local".to_string();

        assert_eq!(cfg.node_id, "mac-studio-tb5");
        assert_eq!(cfg.vram_mb, 131072);
        assert_eq!(cfg.peer_addr.as_deref(), Some("169.254.10.1"));
        assert_eq!(cfg.rdma_device.as_deref(), Some("rdma_en2"));
        assert!(cfg.connect_once);

        run_standby_daemon(cfg, Arc::new(NoopSpawner))
            .await
            .unwrap();
        let hello = hello_rx.await.unwrap();
        match hello {
            NodeToGatewayFrame::StandbyHello {
                node_id,
                hostname,
                vram_mb,
                peer_addr,
                rdma_device,
            } => {
                assert_eq!(node_id, "mac-studio-tb5");
                assert_eq!(hostname, "mac-studio-tb5.local");
                assert_eq!(vram_mb, 131072);
                assert_eq!(peer_addr.as_deref(), Some("169.254.10.1"));
                assert_eq!(rdma_device.as_deref(), Some("rdma_en2"));
            }
            other => panic!("expected StandbyHello, got {other:?}"),
        }
        srv.abort();
    }
}
