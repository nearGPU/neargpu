use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{
    EngineKind, GangBootstrapConfig, GangPeerSpec, GangTransport, ModelEngineConfig,
    SpeculativeDecodingMode, SpeculativeDraftSampling,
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
    pub soft_release_on_stop: bool,
}

pub fn resolve_engine_ready_timeout(default_secs: u64) -> Duration {
    let secs = std::env::var("ENGINE_READY_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_secs);
    Duration::from_secs(secs)
}

fn extra_args_has_flag(extra_args: &[String], flag: &str) -> bool {
    let eq_prefix = format!("{flag}=");
    extra_args
        .iter()
        .any(|arg| arg == flag || arg.starts_with(&eq_prefix))
}

/// Extra argument that turns the persistent cache off. Splash has no such flag, so it is not passed on.
const NO_PERSISTENT_CACHE_FLAG: &str = "--no-persistent-cache";

/// Splash insists on an `OWNER/REPO` name for `--model`, with at most 96 characters after the slash.
/// With `--model-dir` the name only labels its log, so any model ID is turned into one that passes.
fn splash_model_label(model_id: &str) -> String {
    let name: String = model_id
        .chars()
        .take(96)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("local/{name}")
}

pub fn build_splash_serve_args(
    model_id: &str,
    weights_path: &Path,
    port: u16,
    cfg: &ModelEngineConfig,
    draft_weights_path: Option<&Path>,
    persistent_cache_dir: &Path,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = vec![
        "serve".into(),
        "--model".into(),
        splash_model_label(model_id).into(),
        "--model-dir".into(),
        weights_path.as_os_str().to_os_string(),
        "--served-model-name".into(),
        model_id.into(),
        "--announce-served-name".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string().into(),
        "--max-context".into(),
        cfg.context_length.to_string().into(),
    ];

    if !extra_args_has_flag(&cfg.extra_args, NO_PERSISTENT_CACHE_FLAG) {
        if !extra_args_has_flag(&cfg.extra_args, "--persistent-cache") {
            args.push("--persistent-cache".into());
        }
        if !extra_args_has_flag(&cfg.extra_args, "--cache-dir") {
            args.push("--cache-dir".into());
            args.push(persistent_cache_dir.as_os_str().to_os_string());
        }
    }
    if !extra_args_has_flag(&cfg.extra_args, "--decode-gap") {
        args.push("--decode-gap".into());
        args.push("5000".into());
    }
    if !extra_args_has_flag(&cfg.extra_args, "--strict-thinking") {
        args.push("--strict-thinking".into());
        args.push("auto".into());
    }

    if let Some(ref spec) = cfg.speculative_decoding
        && matches!(
            spec.mode,
            SpeculativeDecodingMode::DraftSimple
                | SpeculativeDecodingMode::DraftEagle3
                | SpeculativeDecodingMode::DraftDflash2
        )
        && draft_weights_path.is_none()
        && !extra_args_has_flag(&cfg.extra_args, "--draft-model")
    {
        let mode_str = match spec.mode {
            SpeculativeDecodingMode::DraftSimple => "draft-simple",
            SpeculativeDecodingMode::DraftEagle3 => "draft-eagle3",
            SpeculativeDecodingMode::DraftDflash2 => "draft-dflash2",
            _ => unreachable!(),
        };
        return Err(anyhow!(
            "speculative mode '{mode_str}' requires synced draft model weights"
        ));
    }

    if let Some(draft_path) = draft_weights_path
        && !extra_args_has_flag(&cfg.extra_args, "--draft-model")
    {
        args.push("--draft-model".into());
        args.push(draft_path.as_os_str().to_os_string());
    }

    for extra in &cfg.extra_args {
        if extra != NO_PERSISTENT_CACHE_FLAG {
            args.push(extra.into());
        }
    }

    Ok(args)
}

pub async fn ensure_splash_persistent_cache_dir(cache_dir: &Path) -> Result<PathBuf> {
    let splash_cache_dir = cache_dir.join("splash-cache");
    tokio::fs::create_dir_all(&splash_cache_dir)
        .await
        .with_context(|| {
            format!(
                "failed creating Splash persistent cache directory '{}'",
                splash_cache_dir.display()
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&splash_cache_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .with_context(|| {
                format!(
                    "failed setting 0700 permissions on Splash persistent cache directory '{}'",
                    splash_cache_dir.display()
                )
            })?;
    }
    Ok(splash_cache_dir)
}

#[async_trait]
pub trait EngineBackend: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        vram_required_mb: u32,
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
                if let Some(sampling) = spec.draft_sampling {
                    let sampling_str = match sampling {
                        SpeculativeDraftSampling::Greedy => "greedy",
                        SpeculativeDraftSampling::Probabilistic => "probabilistic",
                    };
                    args.push("--spec-draft-sampling".into());
                    args.push(sampling_str.into());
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
                if let Some(sampling) = spec.draft_sampling {
                    let sampling_str = match sampling {
                        SpeculativeDraftSampling::Greedy => "greedy",
                        SpeculativeDraftSampling::Probabilistic => "probabilistic",
                    };
                    args.push("--spec-draft-sampling".into());
                    args.push(sampling_str.into());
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

/// Builds the standalone `N x N` RDMA interface matrix JSON consumed by Apple MLX's
/// `MLX_IBV_DEVICES` environment variable (`null` on self-diagonal, interface name off-diagonal).
pub fn build_mlx_ibv_devices_json(gang: &GangBootstrapConfig) -> Value {
    let peers = ordered_gang_peers(gang);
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
    Value::Array(devices)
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
            json!({
                "backend": "jaccl",
                "coordinator": gang.coordinator_addr,
                "ips": ips,
                "devices": build_mlx_ibv_devices_json(gang),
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

pub async fn write_mlx_ibv_devices_file(
    cache_dir: &Path,
    gang: &GangBootstrapConfig,
) -> Result<PathBuf> {
    let gang_dir = cache_dir.join("gang");
    tokio::fs::create_dir_all(&gang_dir).await?;
    let safe_id = sanitize_filename_token(&gang.gang_id);
    let path = gang_dir.join(format!("{safe_id}-mlx-ibv-devices-rank-{}.json", gang.rank));
    let payload = serde_json::to_vec_pretty(&build_mlx_ibv_devices_json(gang))?;
    tokio::fs::write(&path, payload).await?;
    Ok(path)
}

fn apply_mlx_distributed_env(
    cmd: &mut Command,
    gang: &GangBootstrapConfig,
    hostfile_path: &Path,
    ibv_devices_path: Option<&Path>,
) {
    let backend_str = match gang.transport {
        GangTransport::Jaccl => "jaccl",
        GangTransport::Ring => "ring",
    };
    cmd.env("MLX_HOSTFILE", hostfile_path)
        .env("MLX_RANK", gang.rank.to_string())
        .env("MLX_WORLD_SIZE", gang.world_size.to_string())
        .env("MLX_DISTRIBUTED_BACKEND", backend_str)
        .env("JACCL_COORDINATOR", &gang.coordinator_addr)
        .env("MLX_JACCL_COORDINATOR", &gang.coordinator_addr);
    if let Some(ibv_path) = ibv_devices_path {
        cmd.env("MLX_IBV_DEVICES", ibv_path);
    }
}

pub fn validate_unsharded_gang_vram_safety(
    vram_required_mb: u32,
    gang: &GangBootstrapConfig,
    allow_unsharded_override: bool,
) -> Result<()> {
    if allow_unsharded_override {
        return Ok(());
    }
    if let Some(rank0) = gang.peers.iter().find(|p| p.rank == 0)
        && rank0.vram_mb > 0
        && vram_required_mb > rank0.vram_mb
    {
        return Err(anyhow!(
            "gang model requires {vram_required_mb} MiB VRAM, which exceeds Rank 0 single-node capacity ({} MiB) without MLX_DISTRIBUTED_BIN or an mlx_lm sharding runtime",
            rank0.vram_mb
        ));
    }
    Ok(())
}

/// Builds a rank-specific `RING_CONFIG` JSON object for multi-node `mistral.rs` (`mistralrs`)
/// ring tensor/pipeline parallelism (`MISTRALRS_NO_NCCL=1`).
/// Assigns each rank's ring data `port` at `collective_port + world_size` so Rank 0's ring `port`
/// never collides with `master_port`.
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
    let right_idx = (my_idx + 1) % world;
    let master = &peers[0];
    let right = &peers[right_idx];
    let ring_port = |idx: usize| -> u16 { peers[idx].collective_port.saturating_add(world as u16) };

    Ok(json!({
        "master_ip": master.peer_addr,
        "master_port": master.collective_port,
        "port": ring_port(my_idx),
        "right_ip": right.peer_addr,
        "right_port": ring_port(right_idx),
        "rank": gang.rank,
        "world_size": gang.world_size,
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
        _vram_required_mb: u32,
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
                    soft_release_on_stop: false,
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
            resolve_engine_ready_timeout(180),
        )
        .await?;

        info!(base_url = %base_url, "llama-server passed /health check");
        Ok(RunningEngine {
            base_url,
            child,
            companion_child: None,
            soft_release_on_stop: false,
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
        _vram_required_mb: u32,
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
                soft_release_on_stop: false,
            });
        }

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/v1/models"),
            &mut child,
            resolve_engine_ready_timeout(180),
        )
        .await?;

        Ok(RunningEngine {
            base_url,
            child,
            companion_child: None,
            soft_release_on_stop: false,
        })
    }
}

const MLX_LM_SHARDED_DRIVER_PY: &str = r#"import argparse, json, os, socket, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import mlx.core as mx
import mlx_lm

ap = argparse.ArgumentParser()
ap.add_argument("--model", required=True)
ap.add_argument("--alias", required=True)
ap.add_argument("--host", default="127.0.0.1")
ap.add_argument("--port", type=int, default=0)
ap.add_argument("--headless-worker", action="store_true")
ap.add_argument("--coord-host", default="127.0.0.1")
ap.add_argument("--coord-port", type=int, default=0)
args, _ = ap.parse_known_args()

backend = os.environ.get("MLX_DISTRIBUTED_BACKEND", "any")
group = mx.distributed.init(backend=backend)
rank = group.rank()
world = group.size()

model, tokenizer = mlx_lm.load(args.model)
if world > 1 and hasattr(model, "shard"):
    model.shard(group)
mx.eval(model.parameters())

def render_prompt(messages):
    if hasattr(tokenizer, "apply_chat_template"):
        return tokenizer.apply_chat_template(messages, tokenize=False, add_generation_prompt=True)
    return "\n".join(f"{m.get('role','user')}: {m.get('content','')}" for m in messages) + "\nassistant:"

# Every rank must leave this loop on the same token. A rank that stops alone leaves the others in
# the middle of the reply, and the next request then mixes with what they are still computing.
# So with every token the ranks add up a stop flag, and all of them act on the previous token's sum.
# That sum is already there, so reading it does not hold up the token that is being computed.
def generate(prompt, max_tokens, on_token=None):
    stop, error, agreed = False, None, None
    for resp in mlx_lm.stream_generate(model, tokenizer, prompt=prompt, max_tokens=max_tokens):
        if on_token is not None and not stop:
            try:
                stop = not on_token(resp)
            except Exception as e:
                stop, error = True, e
        if world > 1:
            previous, agreed = agreed, mx.distributed.all_sum(mx.array(int(stop)), group=group)
            mx.async_eval(agreed)
            if previous is not None and previous.item() > 0:
                break
        elif stop:
            break
    if error is not None:
        raise error

if args.headless_worker or rank > 0:
    while True:
        try:
            sock = socket.create_connection((args.coord_host, args.coord_port), timeout=5.0)
            break
        except OSError:
            time.sleep(0.05)
    # The timeout is for connecting only. Requests can be hours apart.
    sock.settimeout(None)
    f = sock.makefile("r", encoding="utf-8")
    for line in f:
        req = json.loads(line)
        if req.get("cmd") == "stop":
            break
        generate(req["prompt"], req.get("max_tokens", 512))
    sys.exit(0)

followers = []
if world > 1 and args.coord_port > 0:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("0.0.0.0", args.coord_port))
    srv.listen(world)
    while len(followers) < world - 1:
        conn, _ = srv.accept()
        followers.append(conn)

gen_lock = threading.Lock()

def broadcast_cmd(payload):
    raw = (json.dumps(payload) + "\n").encode("utf-8")
    for c in followers:
        try:
            c.sendall(raw)
        except OSError as e:
            raise RuntimeError("lost the connection to a gang follower") from e

class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        return
    def do_GET(self):
        if self.path.startswith("/health"):
            body = b'{"status":"ok"}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path.startswith("/v1/models"):
            body = json.dumps({"object": "list", "data": [{"id": args.alias, "object": "model"}]}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)
    def do_POST(self):
        if not self.path.startswith("/v1/chat/completions"):
            self.send_error(404)
            return
        n = int(self.headers.get("Content-Length", "0"))
        req = json.loads(self.rfile.read(n) or b"{}")
        prompt = render_prompt(req.get("messages", []))
        max_tokens = int(req.get("max_tokens") or 512)
        with gen_lock:
            try:
                if not self.client_left():
                    self.reply(prompt, max_tokens, bool(req.get("stream", False)))
            except ConnectionError:
                pass
    def client_left(self):
        try:
            return self.connection.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) == b""
        except BlockingIOError:
            return False
        except OSError:
            return True
    def send_event(self, event):
        self.wfile.write(f"data: {event}\n\n".encode("utf-8"))
        self.wfile.flush()
    def reply(self, prompt, max_tokens, stream):
        pieces = []
        usage = {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
        def on_token(resp):
            p_toks = getattr(resp, "prompt_tokens", usage["prompt_tokens"])
            c_toks = getattr(resp, "generation_tokens", usage["completion_tokens"] + 1)
            usage.update(prompt_tokens=p_toks, completion_tokens=c_toks, total_tokens=p_toks + c_toks)
            if stream:
                self.send_event(json.dumps({"id": "chatcmpl-mlx", "object": "chat.completion.chunk", "model": args.alias, "choices": [{"index": 0, "delta": {"content": resp.text}, "finish_reason": None}]}))
            else:
                pieces.append(resp.text)
            return not self.client_left()
        if stream:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
        # Nothing may fail between these two lines, or the followers would generate alone.
        broadcast_cmd({"cmd": "gen", "prompt": prompt, "max_tokens": max_tokens})
        generate(prompt, max_tokens, on_token)
        if stream:
            self.send_event(json.dumps({"id": "chatcmpl-mlx", "object": "chat.completion.chunk", "model": args.alias, "choices": [], "usage": usage}))
            self.send_event("[DONE]")
            return
        body = json.dumps({
            "id": "chatcmpl-mlx",
            "object": "chat.completion",
            "model": args.alias,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "".join(pieces)}, "finish_reason": "stop"}],
            "usage": usage
        }).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

ThreadingHTTPServer((args.host, args.port), Handler).serve_forever()
"#;

async fn probe_mlx_python_runtime(preferred_bin: Option<&Path>) -> Option<PathBuf> {
    let candidate = preferred_bin
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("python3"));
    let check = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new(&candidate)
            .arg("-c")
            .arg("import mlx.core, mlx_lm")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
    match check {
        Ok(Ok(status)) if status.success() => Some(candidate),
        _ => None,
    }
}

/// Apple Silicon distributed `MLX` backend supporting macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`)
/// and Thunderbolt 3/4 / LAN / loopback TCP collectives (`ring`).
pub struct MlxBackend {
    custom_runner_bin: Option<PathBuf>,
    mlx_python_bin: Option<PathBuf>,
    allow_unsharded_fallback: bool,
}

impl MlxBackend {
    pub fn new() -> Self {
        let custom_runner_bin = std::env::var("MLX_DISTRIBUTED_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mlx_python_bin = std::env::var("MLX_PYTHON_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let allow_unsharded_fallback =
            std::env::var("MLX_ALLOW_UNSHARDED_FALLBACK").as_deref() == Ok("1");
        Self {
            custom_runner_bin,
            mlx_python_bin,
            allow_unsharded_fallback,
        }
    }
}

#[async_trait]
impl EngineBackend for MlxBackend {
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        vram_required_mb: u32,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        let mut gang_files: Option<(PathBuf, Option<PathBuf>)> = None;
        if let Some(g) = gang {
            let hostfile_path = write_mlx_hostfile(cache_dir, g).await?;
            let ibv_path = if g.transport == GangTransport::Jaccl {
                Some(write_mlx_ibv_devices_file(cache_dir, g).await?)
            } else {
                None
            };
            gang_files = Some((hostfile_path, ibv_path));
        }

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

            if let (Some(g), Some((hostfile_path, ibv_path))) = (gang, gang_files.as_ref()) {
                apply_mlx_distributed_env(&mut cmd, g, hostfile_path, ibv_path.as_deref());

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
                        soft_release_on_stop: false,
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
                resolve_engine_ready_timeout(180),
            )
            .await?;
            return Ok(RunningEngine {
                base_url,
                child,
                companion_child: None,
                soft_release_on_stop: false,
            });
        }

        // 2. Built-in `mlx_lm` sharded distributed driver when `weights_path` is an unpacked MLX
        //    checkpoint directory and Python `mlx_lm` is available (`MLX_PYTHON_BIN` or `python3`).
        if weights_path.is_dir()
            && let Some(py_bin) = probe_mlx_python_runtime(self.mlx_python_bin.as_deref()).await
        {
            let driver_dir = cache_dir.join("gang");
            tokio::fs::create_dir_all(&driver_dir).await?;
            let driver_path = driver_dir.join("neargpu_mlx_sharded_driver.py");
            tokio::fs::write(&driver_path, MLX_LM_SHARDED_DRIVER_PY.as_bytes()).await?;

            let mut cmd = Command::new(&py_bin);
            cmd.arg(&driver_path)
                .arg("--model")
                .arg(weights_path)
                .arg("--alias")
                .arg(model_id)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);

            for extra in &cfg.extra_args {
                cmd.arg(extra);
            }

            if let (Some(g), Some((hostfile_path, ibv_path))) = (gang, gang_files.as_ref()) {
                apply_mlx_distributed_env(&mut cmd, g, hostfile_path, ibv_path.as_deref());
                let peers = ordered_gang_peers(g);
                let coord_host = &peers[0].peer_addr;
                let coord_port = peers[0].collective_port.saturating_add(100);
                cmd.arg("--coord-host")
                    .arg(coord_host)
                    .arg("--coord-port")
                    .arg(coord_port.to_string());

                if g.rank > 0 {
                    cmd.arg("--headless-worker");
                    let mut child = cmd
                        .spawn()
                        .with_context(|| format!("failed spawning {}", py_bin.display()))?;
                    wait_for_process_alive(&mut child, Duration::from_millis(250)).await?;
                    return Ok(RunningEngine {
                        base_url: format!("gang-follower://rank-{}", g.rank),
                        child,
                        companion_child: None,
                        soft_release_on_stop: false,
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
                .with_context(|| format!("failed spawning {}", py_bin.display()))?;
            let base_url = format!("http://127.0.0.1:{port}");
            wait_for_http_ready(
                &format!("{base_url}/health"),
                &mut child,
                resolve_engine_ready_timeout(180),
            )
            .await?;
            return Ok(RunningEngine {
                base_url,
                child,
                companion_child: None,
                soft_release_on_stop: false,
            });
        }

        // 3. Built-in native Rust distributed collective execution (`gang-ring-worker` + Metal engine):
        //    First enforce Rank 0 single-node VRAM safety so we never OOM-load an oversized checkpoint
        //    onto Mac 0 when neither `MLX_DISTRIBUTED_BIN` nor `mlx_lm` sharding is available.
        if let (Some(g), Some((hostfile_path, ibv_path))) = (gang, gang_files.as_ref()) {
            validate_unsharded_gang_vram_safety(
                vram_required_mb,
                g,
                self.allow_unsharded_fallback,
            )?;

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
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);
            apply_mlx_distributed_env(&mut ring_cmd, g, hostfile_path, ibv_path.as_deref());

            let mut ring_child = ring_cmd
                .spawn()
                .context("failed spawning MLX gang-ring-worker")?;
            wait_for_ready_marker(&ready_file, &mut ring_child, Duration::from_secs(30)).await?;

            if g.rank > 0 {
                return Ok(RunningEngine {
                    base_url: format!("gang-follower://rank-{}", g.rank),
                    child: ring_child,
                    companion_child: None,
                    soft_release_on_stop: false,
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

/// Opt-in Apple Silicon `Splash` (`splash serve`) backend supporting `.gguf` files and unpacked
/// MLX checkpoint directories with `0700` persistent SSD prefix caching (`--persistent-cache`),
/// multi-stream `--decode-gap 5000`, `--strict-thinking auto`, S3-synced `--draft-model`, and
/// optional `SPLASH_SOFT_RELEASE=1` (`POST /v1/memory/release`) before graceful `SIGTERM` stop.
pub struct SplashBackend {
    pub binary_path: PathBuf,
    pub ready_timeout: Duration,
    pub soft_release_on_stop: bool,
}

impl SplashBackend {
    pub fn new() -> Self {
        let bin = std::env::var("SPLASH_BIN").unwrap_or_else(|_| {
            if Path::new("/opt/homebrew/bin/splash").exists() {
                "/opt/homebrew/bin/splash".to_string()
            } else {
                "splash".to_string()
            }
        });
        let soft_release_on_stop = std::env::var("SPLASH_SOFT_RELEASE").as_deref() == Ok("1");
        Self {
            binary_path: PathBuf::from(bin),
            ready_timeout: resolve_engine_ready_timeout(300),
            soft_release_on_stop,
        }
    }
}

#[async_trait]
impl EngineBackend for SplashBackend {
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        _vram_required_mb: u32,
        cfg: &ModelEngineConfig,
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
        gang: Option<&GangBootstrapConfig>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        if gang.is_some() {
            return Err(anyhow!(
                "engine 'splash' does not support multi-node gang:// deployments; use a single-node provider or engine 'mlx'"
            ));
        }
        if !lora_mounts.is_empty() {
            warn!(
                lora_count = lora_mounts.len(),
                "engine 'splash' does not consume GGUF LoRA mounts; pass Splash flags via extraArgs if needed"
            );
        }

        if let Some(draft_path) = draft_weights_path
            && draft_path.is_file()
        {
            return Err(anyhow!(
                "engine 'splash' needs its draft model as a folder with config.json and .safetensors weights, but '{}' is a single file; upload the folder with --spec-draft-file <folder>",
                draft_path.display()
            ));
        }

        let splash_cache_dir = ensure_splash_persistent_cache_dir(cache_dir).await?;
        let port = find_free_local_port()?;
        let args = build_splash_serve_args(
            model_id,
            weights_path,
            port,
            cfg,
            draft_weights_path,
            &splash_cache_dir,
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
            cache_dir = %splash_cache_dir.display(),
            ready_timeout_sec = self.ready_timeout.as_secs(),
            "spawning splash serve on Apple Silicon"
        );

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning {}", self.binary_path.display()))?;

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/health"),
            &mut child,
            self.ready_timeout,
        )
        .await?;

        info!(base_url = %base_url, "splash serve passed /health check");
        Ok(RunningEngine {
            base_url,
            child,
            companion_child: None,
            soft_release_on_stop: self.soft_release_on_stop,
        })
    }
}

pub fn build_engine_backend(kind: &EngineKind) -> Box<dyn EngineBackend> {
    match kind {
        EngineKind::LlamaServer => Box::new(LlamaServerBackend::new()),
        EngineKind::MistralRs => Box::new(MistralRsBackend::new()),
        EngineKind::Mlx => Box::new(MlxBackend::new()),
        EngineKind::Splash => Box::new(SplashBackend::new()),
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

        let dflash_cfg = ModelEngineConfig {
            context_length: 65536,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: Some(SpeculativeDecodingConfig {
                mode: SpeculativeDecodingMode::DraftDflash2,
                n_min: None,
                n_max: Some(7),
                n_match: None,
                draft_model_s3_uri: Some("s3://inference-weights/dflash2.gguf".to_string()),
                draft_sampling: Some(SpeculativeDraftSampling::Probabilistic),
            }),
            extra_args: vec![],
        };
        let dflash_args = to_strings(
            build_llama_server_args(
                "muse-30b",
                Path::new("/cache/muse-30b.gguf"),
                18082,
                &dflash_cfg,
                Some(Path::new("/cache/dflash2.gguf")),
                &[],
            )
            .unwrap(),
        );
        assert!(
            dflash_args
                .windows(2)
                .any(|w| w == ["--spec-type", "draft-dflash2"])
        );
        assert!(
            dflash_args
                .windows(2)
                .any(|w| w == ["--spec-draft-model", "/cache/dflash2.gguf"])
        );
        assert!(
            dflash_args
                .windows(2)
                .any(|w| w == ["--spec-draft-n-max", "7"])
        );
        assert!(
            dflash_args
                .windows(2)
                .any(|w| w == ["--spec-draft-sampling", "probabilistic"])
        );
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
        assert_eq!(ring_json["port"], 35004);
        assert_eq!(ring_json["right_ip"], "169.254.10.3");
        assert_eq!(ring_json["right_port"], 35005);
        assert_eq!(ring_json["rank"], 1);
        assert_eq!(ring_json["world_size"], 3);

        let mut rank0_gang = gang.clone();
        rank0_gang.rank = 0;
        let rank0_json = build_mistralrs_ring_config_json(&rank0_gang).unwrap();
        assert_ne!(rank0_json["port"], rank0_json["master_port"]);
        assert_eq!(rank0_json["port"], 35003);
        assert_eq!(rank0_json["right_ip"], "169.254.10.2");
        assert_eq!(rank0_json["right_port"], 35004);

        let mut rank2_gang = gang.clone();
        rank2_gang.rank = 2;
        let rank2_json = build_mistralrs_ring_config_json(&rank2_gang).unwrap();
        assert_eq!(rank2_json["port"], 35005);
        assert_eq!(rank2_json["right_ip"], "169.254.10.1");
        assert_eq!(rank2_json["right_port"], 35003);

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
                8192,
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
            "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n' \"$MLX_HOSTFILE\" \"$MLX_RANK\" \"$MLX_WORLD_SIZE\" \"$MLX_DISTRIBUTED_BACKEND\" \"$JACCL_COORDINATOR\" \"$MLX_JACCL_COORDINATOR\" \"$MLX_IBV_DEVICES\" \"$*\" > \"{}\"\nsleep 30\n",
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
            mlx_python_bin: None,
            allow_unsharded_fallback: false,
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
                65536,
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
        assert_eq!(lines[5], "169.254.10.1:36100");
        assert!(lines[7].contains("--headless-worker"));

        let hostfile_json: Value =
            serde_json::from_slice(&tokio::fs::read(lines[0]).await.unwrap()).unwrap();
        assert_eq!(hostfile_json["backend"], "jaccl");
        assert_eq!(hostfile_json["devices"][0][1], "rdma_en2");
        assert_eq!(hostfile_json["devices"][1][0], "rdma_en3");

        let ibv_json: Value =
            serde_json::from_slice(&tokio::fs::read(lines[6]).await.unwrap()).unwrap();
        assert_eq!(ibv_json, json!([[null, "rdma_en2"], ["rdma_en3", null]]));

        let _ = running.child.kill().await;
        let _ = running.child.wait().await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    #[tokio::test]
    async fn mlx_backend_enforces_rank0_oom_guard_and_invokes_builtin_mlx_python_driver_for_model_dirs()
     {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let gang = GangBootstrapConfig {
            gang_id: "wrk-gang-oom-and-py".to_string(),
            world_size: 2,
            rank: 1,
            transport: GangTransport::Jaccl,
            coordinator_addr: "169.254.10.1:37100".to_string(),
            peers: vec![
                GangPeerSpec {
                    rank: 0,
                    node_id: "mac-0".to_string(),
                    peer_addr: "169.254.10.1".to_string(),
                    collective_port: 37100,
                    vram_mb: 32768,
                    rdma_device: Some("rdma_en2".to_string()),
                },
                GangPeerSpec {
                    rank: 1,
                    node_id: "mac-1".to_string(),
                    peer_addr: "169.254.10.2".to_string(),
                    collective_port: 37101,
                    vram_mb: 32768,
                    rdma_device: Some("rdma_en3".to_string()),
                },
            ],
        };

        // 1. Oversized gang model (49152 MiB > Rank 0's 32768 MiB) without sharding runtime fails fast
        assert!(validate_unsharded_gang_vram_safety(49152, &gang, false).is_err());
        assert!(validate_unsharded_gang_vram_safety(49152, &gang, true).is_ok());
        assert!(validate_unsharded_gang_vram_safety(24576, &gang, false).is_ok());

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-mlx-py-test-{}", uuid::Uuid::new_v4()));
        let model_dir = tmp_dir.join("qwen-mlx-dir");
        tokio::fs::create_dir_all(&model_dir).await.unwrap();
        tokio::fs::write(model_dir.join("config.json"), b"{}")
            .await
            .unwrap();

        let cfg = ModelEngineConfig {
            context_length: 32768,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: None,
            extra_args: vec![],
        };

        let unsharded_backend = MlxBackend {
            custom_runner_bin: None,
            mlx_python_bin: Some(tmp_dir.join("missing-python")),
            allow_unsharded_fallback: false,
        };
        let oom_err = unsharded_backend
            .start(
                "qwen-oversized-gguf",
                &tmp_dir.join("fake.gguf"),
                49152,
                &cfg,
                None,
                &[],
                Some(&gang),
                &tmp_dir,
            )
            .await
            .err()
            .expect("expected Rank 0 OOM guard to reject unsharded oversized gang model");
        assert!(
            oom_err
                .to_string()
                .contains("exceeds Rank 0 single-node capacity")
        );

        // 2. Unpacked MLX directory + available `mlx_lm` Python runtime launches built-in sharded driver
        let py_dump = tmp_dir.join("py_driver_env.txt");
        let mock_py = tmp_dir.join("mock-python3.sh");
        let py_script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-c\" ]; then exit 0; fi\nprintf '%s\\n%s\\n%s\\n%s\\n' \"$MLX_JACCL_COORDINATOR\" \"$MLX_IBV_DEVICES\" \"$MLX_RANK\" \"$*\" > \"{}\"\nsleep 30\n",
            py_dump.display()
        );
        tokio::fs::write(&mock_py, py_script.as_bytes())
            .await
            .unwrap();
        #[cfg(unix)]
        tokio::fs::set_permissions(&mock_py, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let sharded_backend = MlxBackend {
            custom_runner_bin: None,
            mlx_python_bin: Some(mock_py),
            allow_unsharded_fallback: false,
        };
        let mut running = sharded_backend
            .start(
                "qwen-mlx-sharded",
                &model_dir,
                49152,
                &cfg,
                None,
                &[],
                Some(&gang),
                &tmp_dir,
            )
            .await
            .unwrap();
        assert_eq!(running.base_url, "gang-follower://rank-1");

        let dumped = tokio::fs::read_to_string(&py_dump).await.unwrap();
        let lines: Vec<&str> = dumped.lines().collect();
        assert_eq!(lines[0], "169.254.10.1:37100");
        assert!(Path::new(lines[1]).exists());
        assert_eq!(lines[2], "1");
        assert!(lines[3].contains("neargpu_mlx_sharded_driver.py"));
        assert!(lines[3].contains("--coord-host 169.254.10.1"));
        assert!(lines[3].contains("--coord-port 37200"));
        assert!(lines[3].contains("--headless-worker"));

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

    /// Stand-ins for `mlx.core` and `mlx_lm` that let the built-in driver run as two ranks without
    /// MLX or a GPU. Each collective swaps a label with the other rank. Ranks that are out of step
    /// see different labels, and the reply then reads `GARBAGE`, as it would with real weights.
    const FAKE_MLX_CORE_PY: &str = r#"import json, os, socket, time

rank = int(os.environ["MLX_RANK"])
address = ("127.0.0.1", int(os.environ["FAKE_RING_PORT"]))

def connect():
    if rank == 0:
        return socket.create_server(address).accept()[0]
    while True:
        try:
            return socket.create_connection(address)
        except OSError:
            time.sleep(0.02)

peer = connect().makefile("rw")

def swap(label, value=0):
    peer.write(json.dumps([label, value]) + "\n")
    peer.flush()
    other_label, other_value = json.loads(peer.readline())
    return label == other_label, value + other_value

class array:
    def __init__(self, value):
        self.value = value
    def item(self):
        return self.value

class Group:
    def rank(self):
        return rank
    def size(self):
        return 2

class distributed:
    @staticmethod
    def init(backend):
        return Group()
    @staticmethod
    def all_sum(x, group):
        return array(swap("sum", x.item())[1])

def eval(*arrays):
    pass

async_eval = eval
"#;
    const FAKE_MLX_LM_PY: &str = r#"import os, time
from types import SimpleNamespace
import mlx.core as mx

def load(path):
    model = SimpleNamespace(shard=lambda group: None, parameters=lambda: None)
    return model, SimpleNamespace()

def stream_generate(model, tokenizer, prompt, max_tokens):
    with open(f"{os.path.dirname(__file__)}/rank-{mx.rank}.log", "a") as log:
        log.write(prompt.splitlines()[0] + "\n")
    for n in range(max_tokens):
        in_step, _ = mx.swap(f"{prompt} token {n}")
        time.sleep(0.002)
        yield SimpleNamespace(text=f"t{n} " if in_step else "GARBAGE ", prompt_tokens=1, generation_tokens=n + 1)
"#;

    /// The built-in MLX driver running as Rank `0` and Rank `1` on this machine.
    struct FakeGang {
        dir: PathBuf,
        base_url: String,
        head: Child,
        follower: Child,
    }

    impl FakeGang {
        async fn start(driver: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ngpu-mlx-gang-test-{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(dir.join("mlx")).await.unwrap();
            for (name, source) in [
                ("mlx/__init__.py", ""),
                ("mlx/core.py", FAKE_MLX_CORE_PY),
                ("mlx_lm.py", FAKE_MLX_LM_PY),
                ("driver.py", driver),
            ] {
                tokio::fs::write(dir.join(name), source).await.unwrap();
            }
            let port = find_free_local_port().unwrap();
            let coord_port = find_free_local_port().unwrap().to_string();
            let ring_port = find_free_local_port().unwrap().to_string();
            let spawn = |rank: &str, role: &[&str]| {
                Command::new("python3")
                    .arg(dir.join("driver.py"))
                    .args(["--model", "m", "--alias", "m", "--coord-port", &coord_port])
                    .args(role)
                    .env("PYTHONPATH", &dir)
                    .env_remove("PYTHONSAFEPATH")
                    .env("MLX_RANK", rank)
                    .env("FAKE_RING_PORT", &ring_port)
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap()
            };
            let mut head = spawn("0", &["--port", &port.to_string()]);
            let follower = spawn("1", &["--headless-worker"]);
            let base_url = format!("http://127.0.0.1:{port}");
            wait_for_http_ready(
                &format!("{base_url}/health"),
                &mut head,
                Duration::from_secs(20),
            )
            .await
            .unwrap();
            Self {
                dir,
                base_url,
                head,
                follower,
            }
        }

        async fn post(&self, prompt: &str, max_tokens: u32, stream: bool) -> reqwest::Response {
            reqwest::Client::new()
                .post(format!("{}/v1/chat/completions", self.base_url))
                .json(&json!({
                    "messages": [{"role": "user", "content": prompt}],
                    "max_tokens": max_tokens,
                    "stream": stream,
                }))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .unwrap()
        }

        async fn ask(&self, prompt: &str) -> String {
            let body: Value = self.post(prompt, 3, false).await.json().await.unwrap();
            body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .to_string()
        }

        async fn stop(mut self) {
            let _ = self.head.kill().await;
            let _ = self.follower.kill().await;
            let _ = tokio::fs::remove_dir_all(&self.dir).await;
        }
    }

    #[tokio::test]
    async fn mlx_driver_answers_after_an_idle_gap() {
        // Shorten the follower's connect timeout so that a short gap outlasts it
        let driver = MLX_LM_SHARDED_DRIVER_PY.replace("timeout=5.0", "timeout=0.3");
        assert_ne!(driver, MLX_LM_SHARDED_DRIVER_PY);
        let mut gang = FakeGang::start(&driver).await;

        assert_eq!(gang.ask("before the gap").await, "t0 t1 t2 ");
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            gang.follower.try_wait().unwrap().is_none(),
            "the follower must stay while no request arrives"
        );
        assert_eq!(gang.ask("after the gap").await, "t0 t1 t2 ");
        gang.stop().await;
    }

    #[tokio::test]
    async fn mlx_driver_stops_every_rank_together_when_a_client_leaves() {
        // At 2 ms per token this reply would take over three minutes, so the ranks have to cut it short
        const TOO_LONG: u32 = 100_000;
        let gang = FakeGang::start(MLX_LM_SHARDED_DRIVER_PY).await;

        // A client that leaves in the middle of a streamed reply
        let mut streamed = gang.post("streamed", TOO_LONG, true).await;
        for _ in 0..3 {
            assert!(streamed.chunk().await.unwrap().is_some());
        }

        // Another client gives up while it waits for that reply to finish
        let give_up = Duration::from_millis(300);
        let queued = tokio::time::timeout(give_up, gang.post("queued", TOO_LONG, false)).await;
        assert!(queued.is_err());
        drop(streamed);
        assert_eq!(gang.ask("after streamed").await, "t0 t1 t2 ");

        // A client that leaves before a reply that is not streamed
        let whole = tokio::time::timeout(give_up, gang.post("whole", TOO_LONG, false)).await;
        assert!(whole.is_err());
        assert_eq!(gang.ask("after whole").await, "t0 t1 t2 ");

        // Both ranks worked on the same requests, and nobody started the one whose client had left
        let started = "user: streamed\nuser: after streamed\nuser: whole\nuser: after whole\n";
        for rank in 0..2 {
            let log = gang.dir.join(format!("rank-{rank}.log"));
            assert_eq!(tokio::fs::read_to_string(log).await.unwrap(), started);
        }
        gang.stop().await;
    }

    #[test]
    fn builds_splash_serve_args_with_supervised_defaults_draft_model_and_extra_arg_overrides() {
        let cfg = ModelEngineConfig {
            context_length: 65536,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: Some(SpeculativeDecodingConfig {
                mode: SpeculativeDecodingMode::DraftDflash2,
                n_min: None,
                n_max: Some(7),
                n_match: None,
                draft_model_s3_uri: Some("s3://inference-weights/qwen4-dflash2".to_string()),
                draft_sampling: None,
            }),
            extra_args: vec!["--max-concurrent-requests".to_string(), "2".to_string()],
        };
        let cache_dir = Path::new("/cache/splash-cache");

        // Missing draft_weights_path when draft mode is configured returns an error
        assert!(
            build_splash_serve_args(
                "qwen4-coder",
                Path::new("/cache/qwen4.gguf"),
                18090,
                &cfg,
                None,
                cache_dir,
            )
            .is_err()
        );

        let args = to_strings(
            build_splash_serve_args(
                "qwen4-coder",
                Path::new("/cache/qwen4.gguf"),
                18090,
                &cfg,
                Some(Path::new("/cache/qwen4-dflash2")),
                cache_dir,
            )
            .unwrap(),
        );
        assert_eq!(args.first().map(String::as_str), Some("serve"));
        // The weights go in --model-dir; Splash refuses a path as --model
        assert!(
            args.windows(2)
                .any(|w| w == ["--model", "local/qwen4_coder"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--model-dir", "/cache/qwen4.gguf"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--served-model-name", "qwen4-coder"])
        );
        assert!(args.iter().any(|a| a == "--announce-served-name"));
        assert!(args.windows(2).any(|w| w == ["--max-context", "65536"]));
        assert!(args.iter().any(|a| a == "--persistent-cache"));
        assert!(
            args.windows(2)
                .any(|w| w == ["--cache-dir", "/cache/splash-cache"])
        );
        assert!(args.windows(2).any(|w| w == ["--decode-gap", "5000"]));
        assert!(args.windows(2).any(|w| w == ["--strict-thinking", "auto"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--draft-model", "/cache/qwen4-dflash2"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--max-concurrent-requests", "2"])
        );

        // Explicit extra_args overrides avoid duplicate --decode-gap / --strict-thinking flags
        let override_cfg = ModelEngineConfig {
            context_length: 32768,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: None,
            extra_args: vec![
                "--decode-gap".to_string(),
                "2000".to_string(),
                "--strict-thinking".to_string(),
                "off".to_string(),
                "--no-persistent-cache".to_string(),
            ],
        };
        let override_args = to_strings(
            build_splash_serve_args(
                "qwen4-coder",
                Path::new("/cache/qwen4.gguf"),
                18091,
                &override_cfg,
                None,
                cache_dir,
            )
            .unwrap(),
        );
        // Splash has no --no-persistent-cache, so the worker drops it with the flags it turns off
        assert!(!override_args.iter().any(|a| {
            ["--persistent-cache", "--cache-dir", "--no-persistent-cache"].contains(&a.as_str())
        }));
        assert_eq!(
            override_args
                .iter()
                .filter(|a| a.as_str() == "--decode-gap")
                .count(),
            1
        );
        assert_eq!(
            override_args
                .iter()
                .filter(|a| a.as_str() == "--strict-thinking")
                .count(),
            1
        );
        assert!(
            override_args
                .windows(2)
                .any(|w| w == ["--decode-gap", "2000"])
        );
        assert!(
            override_args
                .windows(2)
                .any(|w| w == ["--strict-thinking", "off"])
        );
    }

    #[test]
    fn splash_model_label_is_a_repository_name_for_any_model_id() {
        assert_eq!(
            splash_model_label("muse-glimmer-1.5-128k"),
            "local/muse_glimmer_1_5_128k"
        );
        // Each of these would break Splash's name rules if it were copied as is
        for id in [
            "org/model:Q4",
            "a--b",
            "x..y",
            "repo.git",
            "-lead",
            "caf\u{e9} 4",
            &"m".repeat(200),
        ] {
            let label = splash_model_label(id);
            let name = label.strip_prefix("local/").unwrap();
            assert!((1..=96).contains(&name.len()), "{label}");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn splash_backend_refuses_a_single_file_draft_before_spawning() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-splash-draft-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.unwrap();
        let draft = tmp_dir.join("draft.gguf");
        tokio::fs::write(&draft, b"GGUF").await.unwrap();

        let backend = SplashBackend {
            // Reaching the spawn would fail with a different error
            binary_path: tmp_dir.join("not-a-program"),
            ready_timeout: Duration::from_secs(1),
            soft_release_on_stop: false,
        };
        let cfg = ModelEngineConfig {
            context_length: 32768,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: None,
            extra_args: vec![],
        };
        let err = backend
            .start(
                "qwen4-coder",
                &tmp_dir,
                16384,
                &cfg,
                Some(&draft),
                &[],
                None,
                &tmp_dir,
            )
            .await
            .err()
            .expect("a .gguf draft must be refused");
        assert!(
            err.to_string().contains("--spec-draft-file <folder>"),
            "{err}"
        );

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    #[tokio::test]
    async fn splash_backend_enforces_0700_persistent_cache_dir_and_flushes_on_soft_release_and_sigterm()
     {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-splash-backend-test-{}", uuid::Uuid::new_v4()));
        // Pre-create splash-cache with 0755 to verify ensure_splash_persistent_cache_dir tightens it to 0700
        let pre_cache = tmp_dir.join("splash-cache");
        tokio::fs::create_dir_all(&pre_cache).await.unwrap();
        #[cfg(unix)]
        tokio::fs::set_permissions(&pre_cache, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let boot_dump = tmp_dir.join("splash_boot.json");
        let release_marker = tmp_dir.join("memory_released.marker");
        let sigterm_marker = tmp_dir.join("sigterm_flushed.marker");
        let mock_splash = tmp_dir.join("mock-splash.py");

        let py_stub = format!(
            r#"#!/usr/bin/env python3
import argparse, json, os, re, signal, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Like Splash, refuse unknown flags, a path as --model, missing weights, and a draft that is no folder.
def checked(ok, why):
    def parse(value):
        if not ok(value):
            raise argparse.ArgumentTypeError(why)
        return value
    return parse
REPO_ID = r"[A-Za-z0-9_](?:[A-Za-z0-9._-]*[A-Za-z0-9_])?/[A-Za-z0-9_](?:[A-Za-z0-9._-]{{0,94}}[A-Za-z0-9_])?"
ap = argparse.ArgumentParser(prog="splash")
serve = ap.add_subparsers(required=True).add_parser("serve", allow_abbrev=False)
serve.add_argument("--model", required=True, type=checked(lambda v: re.fullmatch(REPO_ID, v), "must be OWNER/REPO"))
serve.add_argument("--model-dir", required=True, type=checked(os.path.exists, "does not exist"))
serve.add_argument("--draft-model", type=checked(os.path.isdir, "must be a folder"))
for flag in ("--served-model-name", "--host", "--cache-dir", "--cache-history-spacing"):
    serve.add_argument(flag)
for flag in ("--port", "--max-context", "--decode-gap"):
    serve.add_argument(flag, type=int)
for flag in ("--announce-served-name", "--persistent-cache"):
    serve.add_argument(flag, action="store_true")
serve.add_argument("--strict-thinking", choices=("auto", "on", "off"))
args = ap.parse_args()
port = args.port
with open({boot_dump:?}, "w", encoding="utf-8") as f:
    json.dump({{"args": vars(args), "xdg_cache_home": os.environ.get("XDG_CACHE_HOME")}}, f)

class H(BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        return
    def do_GET(self):
        if self.path.startswith("/health"):
            b = b'{{"status":"ok"}}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        else:
            self.send_error(404)
    def do_POST(self):
        if self.path.startswith("/v1/memory/release"):
            with open({release_marker:?}, "w", encoding="utf-8") as f:
                f.write("released\n")
            b = b'{{"status":"released"}}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        else:
            self.send_error(404)

srv = ThreadingHTTPServer(("127.0.0.1", port), H)

def on_sigterm(signum, frame):
    with open({sigterm_marker:?}, "w", encoding="utf-8") as f:
        f.write("flushed\n")
    threading.Thread(target=srv.shutdown, daemon=True).start()

signal.signal(signal.SIGTERM, on_sigterm)
srv.serve_forever()
sys.exit(0)
"#,
            boot_dump = boot_dump.display().to_string(),
            release_marker = release_marker.display().to_string(),
            sigterm_marker = sigterm_marker.display().to_string(),
        );
        tokio::fs::write(&mock_splash, py_stub.as_bytes())
            .await
            .unwrap();
        #[cfg(unix)]
        tokio::fs::set_permissions(&mock_splash, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let backend = SplashBackend {
            binary_path: mock_splash,
            ready_timeout: Duration::from_secs(10),
            soft_release_on_stop: true,
        };
        let cfg = ModelEngineConfig {
            context_length: 65536,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: Some(SpeculativeDecodingConfig {
                mode: SpeculativeDecodingMode::DraftDflash2,
                n_min: None,
                n_max: Some(7),
                n_match: None,
                draft_model_s3_uri: Some("s3://inference-weights/draft".to_string()),
                draft_sampling: None,
            }),
            extra_args: vec!["--cache-history-spacing".to_string(), "8192".to_string()],
        };
        let weights = tmp_dir.join("qwen4.gguf");
        tokio::fs::write(&weights, b"GGUF").await.unwrap();
        let draft = tmp_dir.join("qwen4-draft");
        tokio::fs::create_dir_all(&draft).await.unwrap();

        let running = backend
            .start(
                "qwen4-35b-splash",
                &weights,
                24576,
                &cfg,
                Some(&draft),
                &[],
                None,
                &tmp_dir,
            )
            .await
            .unwrap();
        assert!(running.soft_release_on_stop);

        #[cfg(unix)]
        {
            let mode = tokio::fs::metadata(&pre_cache)
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "Splash persistent cache dir must enforce 0700");
        }

        let boot_info: Value =
            serde_json::from_slice(&tokio::fs::read(&boot_dump).await.unwrap()).unwrap();
        assert_eq!(
            boot_info["args"]["cache_dir"],
            pre_cache.display().to_string()
        );
        assert_eq!(
            boot_info["args"]["model_dir"],
            weights.display().to_string()
        );
        assert_eq!(
            boot_info["args"]["draft_model"],
            draft.display().to_string()
        );
        assert_eq!(boot_info["args"]["served_model_name"], "qwen4-35b-splash");
        // Setting this would move the Hugging Face cache Splash looks in for a draft
        assert_eq!(
            boot_info["xdg_cache_home"].as_str().map(str::to_string),
            std::env::var("XDG_CACHE_HOME").ok()
        );

        let mut spawned = crate::tunnel::SpawnedLocalEngine::from_running(running);
        spawned.stop_with_grace(Duration::from_secs(5)).await;

        assert!(
            release_marker.exists(),
            "expected POST /v1/memory/release before stop when SPLASH_SOFT_RELEASE=1"
        );
        assert!(
            sigterm_marker.exists(),
            "expected graceful SIGTERM handler to flush state before process exit"
        );

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }
}
