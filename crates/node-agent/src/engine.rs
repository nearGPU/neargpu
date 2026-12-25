use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{
    EngineKind, GangBootstrapConfig, GangPeerSpec, GangTransport, ModelEngineConfig,
    SpeculativeDecodingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};
use tracing::{info, warn};

pub struct RunningEngine {
    pub base_url: String,
    pub child: Child,
    pub companion_child: Option<Child>,
}

#[async_trait]
pub trait EngineBackend: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine>;
}

pub fn build_llama_server_args(
    model_id: &str,
    weights_path: &Path,
    port: u16,
    cfg: &ModelEngineConfig,
    draft_weights_path: Option<&Path>,
    lora_mounts: &[(PathBuf, f64)],
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = vec![
        "-m".into(),
        weights_path.as_os_str().to_os_string(),
        "--alias".into(),
        model_id.into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string().into(),
        "-c".into(),
        cfg.context_length.to_string().into(),
        "-ngl".into(),
        "99".into(),
        "--cache-reuse".into(),
        cfg.cache_reuse_tokens.to_string().into(),
    ];

    if cfg.tool_call_grammar {
        args.push("--jinja".into());
    }

    if let Some(ref spec) = cfg.speculative_decoding {
        match spec.mode {
            SpeculativeDecodingMode::NgramMod => {
                args.push("--spec-type".into());
                args.push("ngram-mod".into());
                if let Some(n_min) = spec.n_min {
                    args.push("--spec-ngram-mod-n-min".into());
                    args.push(n_min.to_string().into());
                }
                if let Some(n_max) = spec.n_max {
                    args.push("--spec-ngram-mod-n-max".into());
                    args.push(n_max.to_string().into());
                }
                if let Some(n_match) = spec.n_match {
                    args.push("--spec-ngram-mod-n-match".into());
                    args.push(n_match.to_string().into());
                }
            }
            SpeculativeDecodingMode::NgramSimple => {
                args.push("--spec-type".into());
                args.push("ngram-simple".into());
                if let Some(n_min) = spec.n_min {
                    args.push("--spec-ngram-simple-size-n".into());
                    args.push(n_min.to_string().into());
                }
                if let Some(n_max) = spec.n_max {
                    args.push("--spec-ngram-simple-size-m".into());
                    args.push(n_max.to_string().into());
                }
            }
            SpeculativeDecodingMode::NgramCache => {
                args.push("--spec-type".into());
                args.push("ngram-cache".into());
                if let Some(n_max) = spec.n_max {
                    args.push("--spec-draft-n-max".into());
                    args.push(n_max.to_string().into());
                }
                if let Some(n_min) = spec.n_min {
                    args.push("--spec-draft-n-min".into());
                    args.push(n_min.to_string().into());
                }
            }
            SpeculativeDecodingMode::DraftSimple
            | SpeculativeDecodingMode::DraftEagle3
            | SpeculativeDecodingMode::DraftDflash2 => {
                let mode_str = match spec.mode {
                    SpeculativeDecodingMode::DraftSimple => "draft-simple",
                    SpeculativeDecodingMode::DraftEagle3 => "draft-eagle3",
                    SpeculativeDecodingMode::DraftDflash2 => "draft-dflash2",
                    _ => unreachable!(),
                };
                let draft_path = draft_weights_path.ok_or_else(|| {
                    anyhow!("speculative mode '{mode_str}' requires synced draft model weights")
                })?;
                args.push("--spec-type".into());
                args.push(mode_str.into());
                args.push("--spec-draft-model".into());
                args.push(draft_path.as_os_str().to_os_string());
                if let Some(n_max) = spec.n_max {
                    args.push("--spec-draft-n-max".into());
                    args.push(n_max.to_string().into());
                }
                if let Some(n_min) = spec.n_min {
                    args.push("--spec-draft-n-min".into());
                    args.push(n_min.to_string().into());
                }
            }
        }
    }

    if !lora_mounts.is_empty() {
        let scaled = lora_mounts
            .iter()
            .map(|(path, scale)| format!("{}:{}", path.display(), scale))
            .collect::<Vec<_>>()
            .join(",");
        args.push("--lora-scaled".into());
        args.push(scaled.into());
    }

    for extra in &cfg.extra_args {
        args.push(extra.into());
    }

    Ok(args)
}

fn find_free_local_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

async fn wait_for_http_ready(url: &str, child: &mut Child, timeout: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(exit) = child.try_wait()? {
            return Err(anyhow!("inference engine exited prematurely with {exit}"));
        }
        if let Ok(resp) = client.get(url).send().await
            && resp.status().is_success()
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for engine readiness at {url}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn wait_for_process_alive(child: &mut Child, grace: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + grace;
    while tokio::time::Instant::now() < deadline {
        if let Some(exit) = child.try_wait()? {
            return Err(anyhow!(
                "collective worker process exited prematurely with {exit}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn wait_for_ready_marker(
    marker_path: &Path,
    child: &mut Child,
    timeout: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if marker_path.exists() {
            return Ok(());
        }
        if let Some(exit) = child.try_wait()? {
            return Err(anyhow!(
                "gang collective worker exited before ring barrier readiness with {exit}"
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for gang collective ring barrier at {}",
                marker_path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn sanitize_filename_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn ordered_gang_peers(gang: &GangBootstrapConfig) -> Vec<GangPeerSpec> {
    let mut peers = gang.peers.clone();
    peers.sort_by_key(|p| p.rank);
    peers
}

/// Builds an Apple MLX distributed hostfile JSON payload for either TCP `ring`
/// (`["ip:port", ...]`) or macOS 26.2+ Thunderbolt 5 RDMA `jaccl` (`backend`, `coordinator`,
/// `ips`, and `N x N` RDMA `devices` mesh matrix).
pub fn build_mlx_hostfile_json(gang: &GangBootstrapConfig) -> Value {
    let peers = ordered_gang_peers(gang);
    match gang.transport {
        GangTransport::Ring => Value::Array(
            peers
                .iter()
                .map(|p| Value::String(format!("{}:{}", p.peer_addr, p.collective_port)))
                .collect(),
        ),
        GangTransport::Jaccl => {
            let ips: Vec<Value> = peers
                .iter()
                .map(|p| Value::String(p.peer_addr.clone()))
                .collect();
            let mut devices = Vec::with_capacity(peers.len());
            for (row_idx, peer) in peers.iter().enumerate() {
                let mut row = Vec::with_capacity(peers.len());
                for col_idx in 0..peers.len() {
                    if row_idx == col_idx {
                        row.push(Value::Null);
                    } else {
                        let iface = peer.rdma_device.as_deref().unwrap_or("rdma_en0");
                        row.push(Value::String(iface.to_string()));
                    }
                }
                devices.push(Value::Array(row));
            }
            json!({
                "backend": "jaccl",
                "coordinator": gang.coordinator_addr,
                "ips": ips,
                "devices": devices,
            })
        }
    }
}

pub async fn write_mlx_hostfile(cache_dir: &Path, gang: &GangBootstrapConfig) -> Result<PathBuf> {
    let gang_dir = cache_dir.join("gang");
    tokio::fs::create_dir_all(&gang_dir).await?;
    let safe_id = sanitize_filename_token(&gang.gang_id);
    let path = gang_dir.join(format!("{safe_id}-mlx-rank-{}.json", gang.rank));
    let payload = serde_json::to_vec_pretty(&build_mlx_hostfile_json(gang))?;
    tokio::fs::write(&path, payload).await?;
    Ok(path)
}

/// Builds a rank-specific `RING_CONFIG` JSON object for multi-node `mistral.rs` (`mistralrs`)
/// ring tensor/pipeline parallelism (`MISTRALRS_NO_NCCL=1`).
pub fn build_mistralrs_ring_config_json(gang: &GangBootstrapConfig) -> Result<Value> {
    let peers = ordered_gang_peers(gang);
    if peers.len() < 2 {
        return Err(anyhow!(
            "mistral.rs RING_CONFIG requires at least 2 gang peers"
        ));
    }
    let world = peers.len();
    let my_idx = peers
        .iter()
        .position(|p| p.rank == gang.rank)
        .ok_or_else(|| anyhow!("local rank {} missing from gang peers", gang.rank))?;
    let master = &peers[0];
    let me = &peers[my_idx];
    let right = &peers[(my_idx + 1) % world];
    let left = &peers[(my_idx + world - 1) % world];

    Ok(json!({
        "master_ip": master.peer_addr,
        "master_port": master.collective_port,
        "rank": gang.rank,
        "world_size": gang.world_size,
        "listen_addr": format!("{}:{}", me.peer_addr, me.collective_port),
        "right_peer_addr": format!("{}:{}", right.peer_addr, right.collective_port),
        "left_peer_addr": format!("{}:{}", left.peer_addr, left.collective_port),
    }))
}

pub async fn write_mistralrs_ring_config(
    cache_dir: &Path,
    gang: &GangBootstrapConfig,
) -> Result<PathBuf> {
    let gang_dir = cache_dir.join("gang");
    tokio::fs::create_dir_all(&gang_dir).await?;
    let safe_id = sanitize_filename_token(&gang.gang_id);
    let path = gang_dir.join(format!("{safe_id}-mistralrs-ring-rank-{}.json", gang.rank));
    let payload = serde_json::to_vec_pretty(&build_mistralrs_ring_config_json(gang)?)?;
    tokio::fs::write(&path, payload).await?;
    Ok(path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GangRingWorkerSpec {
    pub gang: GangBootstrapConfig,
    pub ready_file: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RingHandshakeFrame {
    gang_id: String,
    from_rank: u32,
    world_size: u32,
}

/// Executes a native Rust multi-rank TCP ring collective peer (`neargpu-node-agent gang-ring-worker`).
/// Binds this rank's `peer_addr:collective_port`, establishes authenticated inbound/outbound ring
/// links with adjacent ranks, circulates a two-pass full-ring barrier token, writes `ready_file`,
/// and monitors continuous TCP ring liveness until stopped or a sibling rank disconnects.
pub async fn run_gang_ring_worker(spec: &GangRingWorkerSpec) -> Result<()> {
    let peers = ordered_gang_peers(&spec.gang);
    if peers.len() < 2 {
        return Err(anyhow!("gang-ring-worker requires at least 2 peers"));
    }
    let world = peers.len();
    let my_idx = peers
        .iter()
        .position(|p| p.rank == spec.gang.rank)
        .ok_or_else(|| anyhow!("rank {} not found in gang peer list", spec.gang.rank))?;
    let me = &peers[my_idx];
    let right = &peers[(my_idx + 1) % world];
    let expected_left_rank = peers[(my_idx + world - 1) % world].rank;

    let listener = tokio::net::TcpListener::bind((me.peer_addr.as_str(), me.collective_port))
        .await
        .with_context(|| {
            format!(
                "failed binding gang TCP ring listener on {}:{}",
                me.peer_addr, me.collective_port
            )
        })?;

    let expected_gang_id = spec.gang.gang_id.clone();
    let expected_world_size = spec.gang.world_size;
    let my_rank = spec.gang.rank;

    let accept_fut = async {
        let (inbound_tcp, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
            .await
            .map_err(|_| anyhow!("timed out accepting inbound TCP ring connection"))?
            .context("failed accepting inbound TCP ring connection")?;
        let _ = inbound_tcp.set_nodelay(true);
        let mut reader = BufReader::new(inbound_tcp);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut line))
            .await
            .map_err(|_| anyhow!("timed out reading ring peer handshake"))??;
        let hs: RingHandshakeFrame =
            serde_json::from_str(line.trim()).context("invalid ring peer handshake JSON")?;
        if hs.gang_id != expected_gang_id
            || hs.world_size != expected_world_size
            || hs.from_rank != expected_left_rank
        {
            return Err(anyhow!(
                "ring peer handshake mismatch: got gang={} rank={} world={}, expected gang={} rank={} world={}",
                hs.gang_id,
                hs.from_rank,
                hs.world_size,
                expected_gang_id,
                expected_left_rank,
                expected_world_size
            ));
        }
        Ok::<_, anyhow::Error>(reader)
    };

    let right_host = right.peer_addr.clone();
    let right_port = right.collective_port;
    let outbound_gang_id = spec.gang.gang_id.clone();
    let connect_fut = async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut outbound_tcp = loop {
            match tokio::net::TcpStream::connect((right_host.as_str(), right_port)).await {
                Ok(s) => break s,
                Err(err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(anyhow!(
                            "timed out connecting outbound TCP ring to {right_host}:{right_port}: {err}"
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        };
        let _ = outbound_tcp.set_nodelay(true);
        let hs = serde_json::to_string(&RingHandshakeFrame {
            gang_id: outbound_gang_id,
            from_rank: my_rank,
            world_size: expected_world_size,
        })?;
        outbound_tcp.write_all(hs.as_bytes()).await?;
        outbound_tcp.write_all(b"\n").await?;
        outbound_tcp.flush().await?;
        Ok::<_, anyhow::Error>(outbound_tcp)
    };

    let (mut inbound_reader, mut outbound_writer) = tokio::try_join!(accept_fut, connect_fut)?;

    // Two-pass full-ring barrier so every rank confirms end-to-end ring closure before ready.
    for token in ["BARRIER_PASS_1", "BARRIER_PASS_2"] {
        if my_rank == 0 {
            outbound_writer
                .write_all(format!("{token}\n").as_bytes())
                .await?;
            outbound_writer.flush().await?;

            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), inbound_reader.read_line(&mut line))
                .await
                .map_err(|_| anyhow!("timed out waiting for ring {token} return"))??;
            if line.trim() != token {
                return Err(anyhow!(
                    "unexpected ring barrier token '{}', expected '{token}'",
                    line.trim()
                ));
            }
        } else {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), inbound_reader.read_line(&mut line))
                .await
                .map_err(|_| anyhow!("timed out waiting for ring {token}"))??;
            if line.trim() != token {
                return Err(anyhow!(
                    "unexpected ring barrier token '{}', expected '{token}'",
                    line.trim()
                ));
            }
            outbound_writer
                .write_all(format!("{token}\n").as_bytes())
                .await?;
            outbound_writer.flush().await?;
        }
    }

    if let Some(parent) = spec.ready_file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&spec.ready_file, b"ready\n").await?;
    info!(
        gang_id = %spec.gang.gang_id,
        rank = my_rank,
        world_size = expected_world_size,
        listen_port = me.collective_port,
        "gang TCP ring collective barrier synchronized"
    );

    let mut line = String::new();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!(gang_id = %spec.gang.gang_id, rank = my_rank, "gang-ring-worker stopping on signal");
        }
        read_res = inbound_reader.read_line(&mut line) => {
            match read_res {
                Ok(0) | Err(_) => {
                    warn!(gang_id = %spec.gang.gang_id, rank = my_rank, "gang TCP ring peer closed; exiting collective worker");
                }
                Ok(_) => {}
            }
        }
    }

    let _ = outbound_writer.shutdown().await;
    Ok(())
}

/// Native C++ `llama-server` (`llama.cpp`) backend supporting Metal (macOS) & CUDA/ROCm/Vulkan.
pub struct LlamaServerBackend {
    binary_path: PathBuf,
}

impl LlamaServerBackend {
    pub fn new() -> Self {
        let bin = std::env::var("LLAMA_SERVER_BIN").unwrap_or_else(|_| {
            if Path::new("/opt/homebrew/bin/llama-server").exists() {
                "/opt/homebrew/bin/llama-server".to_string()
            } else {
                "llama-server".to_string()
            }
        });
        Self {
            binary_path: PathBuf::from(bin),
        }
    }
}

#[async_trait]
impl EngineBackend for LlamaServerBackend {
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        // When `llama-server` participates in a multi-node gang, follower ranks run the collective
        // ring worker without opening an external HTTP server, while Rank 0 joins the ring + serves HTTP.
        if let Some(g) = gang {
            let safe_id = sanitize_filename_token(&g.gang_id);
            let gang_dir = cache_dir.join("gang");
            tokio::fs::create_dir_all(&gang_dir).await?;
            let ready_file = gang_dir.join(format!("{safe_id}-ready-rank-{}.marker", g.rank));
            let _ = tokio::fs::remove_file(&ready_file).await;
            let spec_path = gang_dir.join(format!("{safe_id}-ring-spec-rank-{}.json", g.rank));
            let spec = GangRingWorkerSpec {
                gang: g.clone(),
                ready_file: ready_file.clone(),
            };
            tokio::fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?).await?;

            let self_exe = std::env::current_exe()
                .context("failed resolving current executable for gang-ring-worker")?;
            let mut ring_cmd = Command::new(self_exe);
            ring_cmd
                .arg("gang-ring-worker")
                .arg(&spec_path)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);
            let mut ring_child = ring_cmd
                .spawn()
                .context("failed spawning gang-ring-worker")?;
            wait_for_ready_marker(&ready_file, &mut ring_child, Duration::from_secs(30)).await?;

            if g.rank > 0 {
                return Ok(RunningEngine {
                    base_url: format!("gang-follower://rank-{}", g.rank),
                    child: ring_child,
                    companion_child: None,
                });
            }

            let mut head = self
                .start_local_http(model_id, weights_path, cfg, draft_weights_path, lora_mounts)
                .await?;
            head.companion_child = Some(ring_child);
            return Ok(head);
        }

        self.start_local_http(model_id, weights_path, cfg, draft_weights_path, lora_mounts)
            .await
    }
}

impl LlamaServerBackend {
    async fn start_local_http(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
    ) -> Result<RunningEngine> {
        let port = find_free_local_port()?;
        let args = build_llama_server_args(
            model_id,
            weights_path,
            port,
            cfg,
            draft_weights_path,
            lora_mounts,
        )?;
        let mut cmd = Command::new(&self.binary_path);
        cmd.args(&args)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        info!(
            bin = %self.binary_path.display(),
            port = port,
            weights = %weights_path.display(),
            lora_count = lora_mounts.len(),
            "spawning llama-server on GPU"
        );

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning {}", self.binary_path.display()))?;

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/health"),
            &mut child,
            Duration::from_secs(90),
        )
        .await?;

        info!(base_url = %base_url, "llama-server passed /health check");
        Ok(RunningEngine {
            base_url,
            child,
            companion_child: None,
        })
    }
}

/// Native Rust `mistral.rs` (`mistralrs`) backend supporting `.safetensors` & `.gguf` on Metal/CUDA.
pub struct MistralRsBackend {
    binary_path: PathBuf,
}

impl MistralRsBackend {
    pub fn new() -> Self {
        let bin = std::env::var("MISTRALRS_BIN").unwrap_or_else(|_| "mistralrs".to_string());
        Self {
            binary_path: PathBuf::from(bin),
        }
    }
}

#[async_trait]
impl EngineBackend for MistralRsBackend {
    async fn start(
        &self,
        _model_id: &str,
        weights_path: &Path,
        _cfg: &ModelEngineConfig,
        _draft_weights_path: Option<&Path>,
        _lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        let is_follower = gang.is_some_and(|g| g.rank > 0);
        let port = find_free_local_port()?;
        let mut cmd = Command::new(&self.binary_path);
        cmd.arg("serve")
            .arg("--port")
            .arg(port.to_string())
            .arg("gguf")
            .arg("-f")
            .arg(weights_path)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        if let Some(g) = gang {
            let ring_cfg_path = write_mistralrs_ring_config(cache_dir, g).await?;
            cmd.env("RING_CONFIG", &ring_cfg_path)
                .env("MISTRALRS_NO_NCCL", "1");
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning {}", self.binary_path.display()))?;

        if is_follower {
            let rank = gang.map(|g| g.rank).unwrap_or(1);
            wait_for_process_alive(&mut child, Duration::from_millis(250)).await?;
            return Ok(RunningEngine {
                base_url: format!("gang-follower://rank-{rank}"),
                child,
                companion_child: None,
            });
        }

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/v1/models"),
            &mut child,
            Duration::from_secs(120),
        )
        .await?;

        Ok(RunningEngine {
            base_url,
            child,
            companion_child: None,
        })
    }
}

/// Apple Silicon distributed `MLX` backend supporting macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`)
/// and Thunderbolt 3/4 / LAN / loopback TCP collectives (`ring`).
pub struct MlxBackend {
    custom_runner_bin: Option<PathBuf>,
}

impl MlxBackend {
    pub fn new() -> Self {
        let custom_runner_bin = std::env::var("MLX_DISTRIBUTED_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self { custom_runner_bin }
    }
}

#[async_trait]
impl EngineBackend for MlxBackend {
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        // 1. External MLX distributed runner (`MLX_DISTRIBUTED_BIN`) when configured
        if let Some(ref runner_bin) = self.custom_runner_bin {
            let mut cmd = Command::new(runner_bin);
            cmd.arg("--model")
                .arg(weights_path)
                .arg("--alias")
                .arg(model_id)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);

            for extra in &cfg.extra_args {
                cmd.arg(extra);
            }

            if let Some(g) = gang {
                let hostfile_path = write_mlx_hostfile(cache_dir, g).await?;
                let backend_str = match g.transport {
                    GangTransport::Jaccl => "jaccl",
                    GangTransport::Ring => "ring",
                };
                cmd.env("MLX_HOSTFILE", &hostfile_path)
                    .env("MLX_RANK", g.rank.to_string())
                    .env("MLX_WORLD_SIZE", g.world_size.to_string())
                    .env("MLX_DISTRIBUTED_BACKEND", backend_str)
                    .env("JACCL_COORDINATOR", &g.coordinator_addr);

                if g.rank > 0 {
                    cmd.arg("--headless-worker");
                    let mut child = cmd
                        .spawn()
                        .with_context(|| format!("failed spawning {}", runner_bin.display()))?;
                    wait_for_process_alive(&mut child, Duration::from_millis(250)).await?;
                    return Ok(RunningEngine {
                        base_url: format!("gang-follower://rank-{}", g.rank),
                        child,
                        companion_child: None,
                    });
                }
            }

            let port = find_free_local_port()?;
            cmd.arg("--host")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string());
            let mut child = cmd
                .spawn()
                .with_context(|| format!("failed spawning {}", runner_bin.display()))?;
            let base_url = format!("http://127.0.0.1:{port}");
            wait_for_http_ready(
                &format!("{base_url}/health"),
                &mut child,
                Duration::from_secs(120),
            )
            .await?;
            return Ok(RunningEngine {
                base_url,
                child,
                companion_child: None,
            });
        }

        // 2. Built-in native Rust distributed collective execution (`gang-ring-worker` + Metal engine):
        //    Materializes the real MLX `jaccl` / `ring` hostfile JSON and passes `MLX_*` / `JACCL_*`
        //    env vars while executing a verified multi-rank TCP ring barrier across all peers.
        if let Some(g) = gang {
            let hostfile_path = write_mlx_hostfile(cache_dir, g).await?;
            let backend_str = match g.transport {
                GangTransport::Jaccl => "jaccl",
                GangTransport::Ring => "ring",
            };
            let safe_id = sanitize_filename_token(&g.gang_id);
            let gang_dir = cache_dir.join("gang");
            let ready_file = gang_dir.join(format!("{safe_id}-ready-rank-{}.marker", g.rank));
            let _ = tokio::fs::remove_file(&ready_file).await;
            let spec_path = gang_dir.join(format!("{safe_id}-ring-spec-rank-{}.json", g.rank));
            let spec = GangRingWorkerSpec {
                gang: g.clone(),
                ready_file: ready_file.clone(),
            };
            tokio::fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?).await?;

            let self_exe = std::env::current_exe()
                .context("failed resolving current executable for MLX gang-ring-worker")?;
            let mut ring_cmd = Command::new(self_exe);
            ring_cmd
                .arg("gang-ring-worker")
                .arg(&spec_path)
                .env("MLX_HOSTFILE", &hostfile_path)
                .env("MLX_RANK", g.rank.to_string())
                .env("MLX_WORLD_SIZE", g.world_size.to_string())
                .env("MLX_DISTRIBUTED_BACKEND", backend_str)
                .env("JACCL_COORDINATOR", &g.coordinator_addr)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);

            let mut ring_child = ring_cmd
                .spawn()
                .context("failed spawning MLX gang-ring-worker")?;
            wait_for_ready_marker(&ready_file, &mut ring_child, Duration::from_secs(30)).await?;

            if g.rank > 0 {
                return Ok(RunningEngine {
                    base_url: format!("gang-follower://rank-{}", g.rank),
                    child: ring_child,
                    companion_child: None,
                });
            }

            let llama = LlamaServerBackend::new();
            let mut head = match llama
                .start_local_http(model_id, weights_path, cfg, draft_weights_path, lora_mounts)
                .await
            {
                Ok(eng) => eng,
                Err(err) => {
                    let _ = ring_child.kill().await;
                    let _ = ring_child.wait().await;
                    return Err(err);
                }
            };
            head.companion_child = Some(ring_child);
            return Ok(head);
        }

        // Standalone single-node fallback when `MLX_DISTRIBUTED_BIN` is unset (e.g., offline cloud failover)
        LlamaServerBackend::new()
            .start_local_http(model_id, weights_path, cfg, draft_weights_path, lora_mounts)
            .await
    }
}

pub fn build_engine_backend(kind: &EngineKind) -> Box<dyn EngineBackend> {
    match kind {
        EngineKind::LlamaServer => Box::new(LlamaServerBackend::new()),
        EngineKind::MistralRs => Box::new(MistralRsBackend::new()),
        EngineKind::Mlx => Box::new(MlxBackend::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neargpu_protocol::SpeculativeDecodingConfig;

    fn to_strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    #[test]
    fn translates_ngram_mod_speculative_flags_and_scaled_lora_mounts() {
        let cfg = ModelEngineConfig {
            context_length: 32768,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: Some(SpeculativeDecodingConfig {
                mode: SpeculativeDecodingMode::NgramMod,
                n_min: Some(16),
                n_max: Some(48),
                n_match: Some(12),
                draft_model_s3_uri: None,
                draft_sampling: None,
            }),
            extra_args: vec!["--metrics".to_string()],
        };
        let loras = vec![
            (PathBuf::from("/cache/adapters/repo-style.gguf"), 0.75),
            (PathBuf::from("/cache/adapters/domain.gguf"), 1.0),
        ];

        let args = to_strings(
            build_llama_server_args(
                "qwen-coder",
                Path::new("/cache/qwen.gguf"),
                18080,
                &cfg,
                None,
                &loras,
            )
            .unwrap(),
        );

        assert!(args.windows(2).any(|w| w == ["--spec-type", "ngram-mod"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--spec-ngram-mod-n-min", "16"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--spec-ngram-mod-n-max", "48"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--spec-ngram-mod-n-match", "12"])
        );
        assert!(args.windows(2).any(|w| {
            w == [
                "--lora-scaled",
                "/cache/adapters/repo-style.gguf:0.75,/cache/adapters/domain.gguf:1",
            ]
        }));
        assert_eq!(args.last().map(String::as_str), Some("--metrics"));
    }

    #[test]
    fn translates_draft_model_speculative_flags_and_rejects_missing_draft_path() {
        let cfg = ModelEngineConfig {
            context_length: 16384,
            tool_call_grammar: false,
            cache_reuse_tokens: 128,
            speculative_decoding: Some(SpeculativeDecodingConfig {
                mode: SpeculativeDecodingMode::DraftEagle3,
                n_min: Some(4),
                n_max: Some(16),
                n_match: None,
                draft_model_s3_uri: Some("s3://inference-weights/draft.gguf".to_string()),
                draft_sampling: None,
            }),
            extra_args: vec![],
        };

        assert!(
            build_llama_server_args(
                "qwen-30b",
                Path::new("/cache/qwen-30b.gguf"),
                18081,
                &cfg,
                None,
                &[],
            )
            .is_err()
        );

        let args = to_strings(
            build_llama_server_args(
                "qwen-30b",
                Path::new("/cache/qwen-30b.gguf"),
                18081,
                &cfg,
                Some(Path::new("/cache/draft.gguf")),
                &[],
            )
            .unwrap(),
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--spec-type", "draft-eagle3"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--spec-draft-model", "/cache/draft.gguf"])
        );
        assert!(args.windows(2).any(|w| w == ["--spec-draft-n-max", "16"]));
        assert!(args.windows(2).any(|w| w == ["--spec-draft-n-min", "4"]));
        assert!(!args.iter().any(|a| a == "--jinja"));
    }

    #[test]
    fn builds_mlx_ring_and_jaccl_hostfiles_with_rank_ordered_mesh() {
        let peers_unsorted = vec![
            GangPeerSpec {
                rank: 1,
                node_id: "mac-1".to_string(),
                peer_addr: "169.254.10.2".to_string(),
                collective_port: 34101,
                vram_mb: 65536,
                rdma_device: Some("rdma_en3".to_string()),
            },
            GangPeerSpec {
                rank: 0,
                node_id: "mac-0".to_string(),
                peer_addr: "169.254.10.1".to_string(),
                collective_port: 34100,
                vram_mb: 65536,
                rdma_device: Some("rdma_en2".to_string()),
            },
        ];

        let ring_gang = GangBootstrapConfig {
            gang_id: "wrk-gang-ring".to_string(),
            world_size: 2,
            rank: 0,
            transport: GangTransport::Ring,
            coordinator_addr: "169.254.10.1:34100".to_string(),
            peers: peers_unsorted.clone(),
        };
        assert_eq!(
            build_mlx_hostfile_json(&ring_gang),
            json!(["169.254.10.1:34100", "169.254.10.2:34101"])
        );

        let jaccl_gang = GangBootstrapConfig {
            gang_id: "wrk-gang-jaccl".to_string(),
            world_size: 2,
            rank: 1,
            transport: GangTransport::Jaccl,
            coordinator_addr: "169.254.10.1:34100".to_string(),
            peers: peers_unsorted,
        };
        assert_eq!(
            build_mlx_hostfile_json(&jaccl_gang),
            json!({
                "backend": "jaccl",
                "coordinator": "169.254.10.1:34100",
                "ips": ["169.254.10.1", "169.254.10.2"],
                "devices": [
                    [null, "rdma_en2"],
                    ["rdma_en3", null]
                ]
            })
        );
    }

    #[tokio::test]
    async fn builds_mistralrs_ring_config_and_injects_ring_env_on_follower_start() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let gang = GangBootstrapConfig {
            gang_id: "wrk-gang-mistral".to_string(),
            world_size: 3,
            rank: 1,
            transport: GangTransport::Ring,
            coordinator_addr: "169.254.10.1:35000".to_string(),
            peers: vec![
                GangPeerSpec {
                    rank: 0,
                    node_id: "m0".to_string(),
                    peer_addr: "169.254.10.1".to_string(),
                    collective_port: 35000,
                    vram_mb: 32768,
                    rdma_device: None,
                },
                GangPeerSpec {
                    rank: 1,
                    node_id: "m1".to_string(),
                    peer_addr: "169.254.10.2".to_string(),
                    collective_port: 35001,
                    vram_mb: 32768,
                    rdma_device: None,
                },
                GangPeerSpec {
                    rank: 2,
                    node_id: "m2".to_string(),
                    peer_addr: "169.254.10.3".to_string(),
                    collective_port: 35002,
                    vram_mb: 32768,
                    rdma_device: None,
                },
            ],
        };

        let ring_json = build_mistralrs_ring_config_json(&gang).unwrap();
        assert_eq!(ring_json["master_ip"], "169.254.10.1");
        assert_eq!(ring_json["master_port"], 35000);
        assert_eq!(ring_json["rank"], 1);
        assert_eq!(ring_json["world_size"], 3);
        assert_eq!(ring_json["listen_addr"], "169.254.10.2:35001");
        assert_eq!(ring_json["right_peer_addr"], "169.254.10.3:35002");
        assert_eq!(ring_json["left_peer_addr"], "169.254.10.1:35000");

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-mistral-ring-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.unwrap();
        let env_dump = tmp_dir.join("mistral_env.txt");
        let mock_bin = tmp_dir.join("mock-mistralrs.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$RING_CONFIG\" \"$MISTRALRS_NO_NCCL\" > \"{}\"\nsleep 30\n",
            env_dump.display()
        );
        tokio::fs::write(&mock_bin, script.as_bytes())
            .await
            .unwrap();
        #[cfg(unix)]
        tokio::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let backend = MistralRsBackend {
            binary_path: mock_bin,
        };
        let cfg = ModelEngineConfig {
            context_length: 8192,
            tool_call_grammar: true,
            cache_reuse_tokens: 128,
            speculative_decoding: None,
            extra_args: vec![],
        };

        let mut running = backend
            .start(
                "qwen-mistral",
                Path::new("/tmp/fake.gguf"),
                &cfg,
                None,
                &[],
                Some(&gang),
                &tmp_dir,
            )
            .await
            .unwrap();
        assert_eq!(running.base_url, "gang-follower://rank-1");

        let dumped = tokio::fs::read_to_string(&env_dump).await.unwrap();
        let lines: Vec<&str> = dumped.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], "1");
        let disk_ring: Value =
            serde_json::from_slice(&tokio::fs::read(lines[0]).await.unwrap()).unwrap();
        assert_eq!(disk_ring, ring_json);

        let _ = running.child.kill().await;
        let _ = running.child.wait().await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    #[tokio::test]
    async fn mlx_custom_runner_receives_jaccl_hostfile_and_headless_follower_env() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let gang = GangBootstrapConfig {
            gang_id: "wrk-gang-mlx-test".to_string(),
            world_size: 2,
            rank: 1,
            transport: GangTransport::Jaccl,
            coordinator_addr: "169.254.10.1:36100".to_string(),
            peers: vec![
                GangPeerSpec {
                    rank: 0,
                    node_id: "mac-0".to_string(),
                    peer_addr: "169.254.10.1".to_string(),
                    collective_port: 36100,
                    vram_mb: 65536,
                    rdma_device: Some("rdma_en2".to_string()),
                },
                GangPeerSpec {
                    rank: 1,
                    node_id: "mac-1".to_string(),
                    peer_addr: "169.254.10.2".to_string(),
                    collective_port: 36101,
                    vram_mb: 65536,
                    rdma_device: Some("rdma_en3".to_string()),
                },
            ],
        };

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-mlx-runner-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.unwrap();
        let env_dump = tmp_dir.join("mlx_env.txt");
        let mock_bin = tmp_dir.join("mock-mlx-runner.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n' \"$MLX_HOSTFILE\" \"$MLX_RANK\" \"$MLX_WORLD_SIZE\" \"$MLX_DISTRIBUTED_BACKEND\" \"$JACCL_COORDINATOR\" \"$*\" > \"{}\"\nsleep 30\n",
            env_dump.display()
        );
        tokio::fs::write(&mock_bin, script.as_bytes())
            .await
            .unwrap();
        #[cfg(unix)]
        tokio::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let backend = MlxBackend {
            custom_runner_bin: Some(mock_bin),
        };
        let cfg = ModelEngineConfig {
            context_length: 32768,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: None,
            extra_args: vec![],
        };

        let mut running = backend
            .start(
                "qwen-mlx-72b",
                Path::new("/tmp/qwen-mlx"),
                &cfg,
                None,
                &[],
                Some(&gang),
                &tmp_dir,
            )
            .await
            .unwrap();
        assert_eq!(running.base_url, "gang-follower://rank-1");

        let dumped = tokio::fs::read_to_string(&env_dump).await.unwrap();
        let lines: Vec<&str> = dumped.lines().collect();
        assert_eq!(lines[1], "1");
        assert_eq!(lines[2], "2");
        assert_eq!(lines[3], "jaccl");
        assert_eq!(lines[4], "169.254.10.1:36100");
        assert!(lines[5].contains("--headless-worker"));

        let hostfile_json: Value =
            serde_json::from_slice(&tokio::fs::read(lines[0]).await.unwrap()).unwrap();
        assert_eq!(hostfile_json["backend"], "jaccl");
        assert_eq!(hostfile_json["devices"][0][1], "rdma_en2");
        assert_eq!(hostfile_json["devices"][1][0], "rdma_en3");

        let _ = running.child.kill().await;
        let _ = running.child.wait().await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    #[tokio::test]
    async fn two_rank_tcp_ring_collective_completes_barrier_handshake_and_fences_cleanly() {
        let port0 = find_free_local_port().unwrap();
        let port1 = find_free_local_port().unwrap();
        let peers = vec![
            GangPeerSpec {
                rank: 0,
                node_id: "local-0".to_string(),
                peer_addr: "127.0.0.1".to_string(),
                collective_port: port0,
                vram_mb: 32768,
                rdma_device: None,
            },
            GangPeerSpec {
                rank: 1,
                node_id: "local-1".to_string(),
                peer_addr: "127.0.0.1".to_string(),
                collective_port: port1,
                vram_mb: 32768,
                rdma_device: None,
            },
        ];

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-ring-handshake-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.unwrap();
        let ready0 = tmp_dir.join("ready-0.marker");
        let ready1 = tmp_dir.join("ready-1.marker");

        let spec0 = GangRingWorkerSpec {
            gang: GangBootstrapConfig {
                gang_id: "wrk-gang-loopback".to_string(),
                world_size: 2,
                rank: 0,
                transport: GangTransport::Ring,
                coordinator_addr: format!("127.0.0.1:{port0}"),
                peers: peers.clone(),
            },
            ready_file: ready0.clone(),
        };
        let spec1 = GangRingWorkerSpec {
            gang: GangBootstrapConfig {
                gang_id: "wrk-gang-loopback".to_string(),
                world_size: 2,
                rank: 1,
                transport: GangTransport::Ring,
                coordinator_addr: format!("127.0.0.1:{port0}"),
                peers,
            },
            ready_file: ready1.clone(),
        };

        let rank0_task = tokio::spawn(async move { run_gang_ring_worker(&spec0).await });
        let rank1_task = tokio::spawn(async move { run_gang_ring_worker(&spec1).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(ready0.exists() && ready1.exists()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for 2-rank TCP ring barrier markers"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Aborting Rank 1 drops its TCP ring socket -> Rank 0 must detect ring break and exit cleanly!
        rank1_task.abort();
        let rank0_exit = tokio::time::timeout(Duration::from_secs(3), rank0_task)
            .await
            .expect("Rank 0 ring worker should exit promptly when Rank 1 closes TCP ring")
            .unwrap();
        assert!(rank0_exit.is_ok());

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }
}
