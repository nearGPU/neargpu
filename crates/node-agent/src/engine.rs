use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{
    EngineKind, GangBootstrapConfig, GangPeerSpec, GangTransport, ModelEngineConfig,
    SpeculativeDecodingMode, SpeculativeDraftSampling,
};
use neargpu_provisioner::http_client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ffi::OsString,
    net::TcpListener,
    path::{Component, Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, Command},
    task::JoinHandle,
};
use tracing::{info, warn};
use uuid::Uuid;

/// How many of an engine's last lines are kept. A crash can write a long backtrace after its cause.
const KEPT_LINES: usize = 200;

/// How many characters of a line go into an error.
const LONGEST_LINE: usize = 400;

/// Who gets to read why an engine has not started, or has stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Operator,
    /// What `llama-server` writes is not for them, because it can contain paths or a part of a request.
    Clients,
}

pub struct RunningEngine {
    pub base_url: String,
    pub child: Child,
    pub companion_child: Option<Child>,
    pub soft_release_on_stop: bool,
    pub stderr_tail: Option<StderrTail>,
}

impl RunningEngine {
    fn new(base_url: String, child: Child) -> Self {
        Self {
            base_url,
            child,
            companion_child: None,
            soft_release_on_stop: false,
            stderr_tail: None,
        }
    }

    /// Rank `1` and above serve no HTTP, so there is no address to send requests to.
    fn follower(rank: u32, child: Child) -> Self {
        Self::new(format!("gang-follower://rank-{rank}"), child)
    }
}

/// Passes an engine's stderr on to ours and keeps its last lines, so that a failure can say why.
pub struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    copying: JoinHandle<()>,
    /// Who may read these lines
    audience: Audience,
}

impl StderrTail {
    fn follow(stderr: ChildStderr, audience: Audience) -> Self {
        Self::copy(stderr, tokio::io::stderr(), audience)
    }

    fn copy(
        from: impl AsyncRead + Unpin + Send + 'static,
        mut to: impl AsyncWrite + Unpin + Send + 'static,
        audience: Audience,
    ) -> Self {
        let lines = Arc::<Mutex<VecDeque<String>>>::default();
        let kept = Arc::clone(&lines);
        let copying = tokio::spawn(async move {
            let mut from = BufReader::new(from);
            let mut line = Vec::new();
            loop {
                // A line without an end comes in pieces, so that it cannot fill the memory
                let mut piece = (&mut from).take(8192);
                if !matches!(piece.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
                    return;
                }
                let _ = to.write_all(&line).await;
                let _ = to.flush().await;
                let text = String::from_utf8_lossy(&line);
                if !text.trim().is_empty() {
                    let mut kept = kept.lock().unwrap();
                    if kept.len() == KEPT_LINES {
                        kept.pop_front();
                    }
                    kept.push_back(text.trim().chars().take(LONGEST_LINE).collect());
                }
                line.clear();
            }
        });
        Self {
            lines,
            copying,
            audience,
        }
    }

    /// Waits until everything that the engine has written is in our own log. Not for long, because a
    /// process that the engine has started can keep stderr open.
    pub async fn finish(&mut self) {
        if !self.copying.is_finished() {
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.copying).await;
        }
    }

    /// Why `llama-server` has ended, in its own words. It names the cause first, and then what follows
    /// from it, so these are its first lines about an error.
    async fn cause(&mut self, status: ExitStatus) -> Option<String> {
        self.finish().await;
        let lines = self.lines.lock().unwrap();
        let errors = lines.iter().filter(|line| names_an_error(line));
        let mut cause: Vec<&str> = errors.take(3).map(String::as_str).collect();
        if cause.is_empty() && has_said_why(status) {
            cause.extend(lines.back().map(String::as_str));
        }
        (!cause.is_empty()).then(|| cause.join("; "))
    }
}

/// Whether a line of `llama-server` is about an error. Its log marks each line with a level, as in
/// `0.00.193.607 E gguf_init: …`, and that decides, because a warning can say "failed" as well. A line
/// without a mark, such as the last ones of a crash, has to sound like an error.
fn names_an_error(line: &str) -> bool {
    let mut first_words = line.split_whitespace().take(2);
    if let Some(level) = first_words.find(|word| ["D", "I", "W", "E"].contains(word)) {
        return level == "E";
    }
    let line = line.to_lowercase();
    ["error", "fail", "what():"]
        .iter()
        .any(|sound| line.contains(sound))
}

/// Whether the last line of a process can be the reason of its end. One that exits or aborts says why
/// before it does. For one that any other signal ends, it is just a line.
fn has_said_why(status: ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        matches!(status.signal(), None | Some(6))
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        true
    }
}

/// Tells clients how an engine process ended, with the last thing it wrote if that can be the reason and
/// they may read it.
pub async fn describe_exit(status: ExitStatus, stderr_tail: Option<&mut StderrTail>) -> String {
    if let Some(tail) = stderr_tail
        && tail.audience == Audience::Clients
        && has_said_why(status)
    {
        tail.finish().await;
        if let Some(last_line) = tail.lines.lock().unwrap().back() {
            return format!("stopped ({status}): {last_line}");
        }
    }
    format!("stopped ({status})")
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
    let client = http_client().timeout(Duration::from_secs(2)).build()?;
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
            "gang model requires {vram_required_mb} MiB VRAM, which exceeds Rank 0 single-node capacity ({} MiB), and a single weights file is not split without MLX_DISTRIBUTED_BIN: push an MLX model folder instead",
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
    audience: Audience,
}

impl LlamaServerBackend {
    pub fn new(audience: Audience) -> Self {
        let bin = std::env::var("LLAMA_SERVER_BIN").unwrap_or_else(|_| {
            if Path::new("/opt/homebrew/bin/llama-server").exists() {
                "/opt/homebrew/bin/llama-server".to_string()
            } else {
                "llama-server".to_string()
            }
        });
        Self {
            binary_path: PathBuf::from(bin),
            audience,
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
                return Ok(RunningEngine::follower(g.rank, ring_child));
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
            .stderr(match self.audience {
                Audience::Operator => Stdio::piped(),
                Audience::Clients => Stdio::inherit(),
            })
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
        let stderr = child.stderr.take();
        let mut stderr_tail = stderr.map(|stderr| StderrTail::follow(stderr, self.audience));

        let base_url = format!("http://127.0.0.1:{port}");
        let health_url = format!("{base_url}/health");
        let ready_timeout = resolve_engine_ready_timeout(180);
        let ready = wait_for_http_ready(&health_url, &mut child, ready_timeout).await;
        if let Err(err) = ready {
            let cause = match (&mut stderr_tail, child.try_wait()?) {
                (Some(tail), Some(status)) => tail.cause(status).await,
                _ => None,
            };
            return Err(match cause {
                Some(cause) => anyhow!("{err}: {cause}"),
                None => err,
            });
        }

        info!(base_url = %base_url, "llama-server passed /health check");
        Ok(RunningEngine {
            stderr_tail,
            ..RunningEngine::new(base_url, child)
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
            return Ok(RunningEngine::follower(rank, child));
        }

        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/v1/models"),
            &mut child,
            resolve_engine_ready_timeout(180),
        )
        .await?;

        Ok(RunningEngine::new(base_url, child))
    }
}

/// Runs `mlx-lm`'s HTTP server with the few changes that a worker needs. The script explains them.
const MLX_LM_LAUNCHER_PY: &str = include_str!("mlx_lm_launcher.py");

/// Writes the starter into the cache. The starter itself keeps Python from looking for modules there.
/// Workers can share a cache folder, so the file is replaced in one step.
async fn write_mlx_lm_launcher(cache_dir: &Path) -> Result<PathBuf> {
    let dir = cache_dir.join("mlx-launcher");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join("mlx_lm_launcher.py");
    let temp = dir.join(format!("{}.tmp", Uuid::new_v4()));
    tokio::fs::write(&temp, MLX_LM_LAUNCHER_PY).await?;
    tokio::fs::rename(&temp, &path).await?;
    Ok(path)
}

/// Returns a folder in which the model ID, taken as a path, leads to the weights. An ID can contain
/// slashes, so every model gets a folder of its own.
async fn link_model_folder(
    cache_dir: &Path,
    model_id: &str,
    weights_path: &Path,
) -> Result<PathBuf> {
    let is_plain = |part| matches!(part, Component::Normal(_));
    if model_id.is_empty() || !Path::new(model_id).components().all(is_plain) {
        return Err(anyhow!(
            "model ID '{model_id}' cannot be used as a file name"
        ));
    }
    let dir = cache_dir
        .join("mlx-models")
        .join(sanitize_filename_token(model_id));
    let link = dir.join(model_id);
    let temp = link.with_file_name(format!("{}.tmp", Uuid::new_v4()));
    if let Some(parent) = link.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    #[cfg(unix)]
    tokio::fs::symlink(tokio::fs::canonicalize(weights_path).await?, &temp).await?;
    #[cfg(not(unix))]
    tokio::fs::symlink_dir(tokio::fs::canonicalize(weights_path).await?, &temp).await?;
    tokio::fs::rename(&temp, &link).await?;
    Ok(dir)
}

/// Apple Silicon distributed `MLX` backend supporting macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`)
/// and Thunderbolt 3/4 / LAN / loopback TCP collectives (`ring`).
pub struct MlxBackend {
    custom_runner_bin: Option<PathBuf>,
    mlx_python_bin: Option<PathBuf>,
    allow_unsharded_fallback: bool,
    audience: Audience,
}

/// What MLX needs to find the other ranks: the gang, its hostfile and, for RDMA, its device file.
type MlxGang<'a> = (&'a GangBootstrapConfig, &'a (PathBuf, Option<PathBuf>));

impl MlxBackend {
    pub fn new(audience: Audience) -> Self {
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
            audience,
        }
    }

    /// Runs `mlx-lm`'s server on a model folder, on this machine alone or as one rank of a gang.
    async fn start_mlx_lm_server(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
        gang: Option<MlxGang<'_>>,
        cache_dir: &Path,
    ) -> Result<RunningEngine> {
        let launcher_path = write_mlx_lm_launcher(cache_dir).await?;
        let models_dir = link_model_folder(cache_dir, model_id, weights_path).await?;
        let ready_file = std::env::temp_dir().join(format!("ngpu-mlx-{}.ready", Uuid::new_v4()));
        let python_bin = self
            .mlx_python_bin
            .clone()
            .unwrap_or_else(|| PathBuf::from("python3"));

        let mut cmd = Command::new(&python_bin);
        cmd.arg(&launcher_path)
            .arg(&models_dir)
            .arg(&ready_file)
            .args(["--model", model_id])
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if !extra_args_has_flag(&cfg.extra_args, "--max-tokens") {
            cmd.args(["--max-tokens", &cfg.context_length.to_string()]);
        }
        cmd.args(&cfg.extra_args);
        if let Some((g, (hostfile_path, ibv_path))) = gang {
            apply_mlx_distributed_env(&mut cmd, g, hostfile_path, ibv_path.as_deref());
        }
        let follower_rank = gang.map(|(g, _)| g.rank).filter(|&rank| rank > 0);
        let port = find_free_local_port()?;
        let base_url = format!("http://127.0.0.1:{port}");
        if follower_rank.is_none() {
            cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()]);
        }

        info!(
            python = %python_bin.display(),
            weights = %weights_path.display(),
            rank = follower_rank.unwrap_or(0),
            "starting mlx-lm's server"
        );
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "cannot run {}: point MLX_PYTHON_BIN at a Python that has mlx-lm 0.32 or later",
                python_bin.display()
            )
        })?;
        let stderr = child.stderr.take();
        let mut stderr_tail = stderr.map(|stderr| StderrTail::follow(stderr, Audience::Clients));

        let http = http_client().build()?;
        let ready_timeout = resolve_engine_ready_timeout(180);
        let ready = tokio::time::timeout(ready_timeout, async {
            let pause = Duration::from_millis(50);
            while !ready_file.exists() {
                tokio::time::sleep(pause).await;
            }
            let health_url = format!("{base_url}/health");
            while follower_rank.is_none()
                && !http
                    .get(&health_url)
                    .send()
                    .await
                    .is_ok_and(|resp| resp.status().is_success())
            {
                tokio::time::sleep(pause).await;
            }
        });
        let started = tokio::select! {
            status = child.wait() => Err(describe_exit(status?, stderr_tail.as_mut()).await),
            ready = ready => ready.map_err(|_| {
                let secs = ready_timeout.as_secs();
                format!("did not load the model within {secs} seconds (ENGINE_READY_TIMEOUT_SEC)")
            }),
        };
        let _ = tokio::fs::remove_file(&ready_file).await;
        started.map_err(|reason| anyhow!("mlx-lm's server {reason}"))?;

        let engine = match follower_rank {
            Some(rank) => RunningEngine::follower(rank, child),
            None => RunningEngine::new(base_url, child),
        };
        Ok(RunningEngine {
            stderr_tail,
            ..engine
        })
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
        // Absolute, because `mlx-lm`'s server changes to another folder
        let cache_dir = &std::path::absolute(cache_dir)?;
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
                    return Ok(RunningEngine::follower(g.rank, child));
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
            return Ok(RunningEngine::new(base_url, child));
        }

        // 2. `mlx-lm`'s server for model folders. If it cannot run, the start fails, because the
        //    engines below cannot read a folder.
        if weights_path.is_dir() {
            if draft_weights_path.is_some() || !lora_mounts.is_empty() {
                warn!(
                    "mlx-lm's server runs without the draft model and LoRA adapters of this model"
                );
            }
            let gang = gang.zip(gang_files.as_ref());
            return self
                .start_mlx_lm_server(model_id, weights_path, cfg, gang, cache_dir)
                .await;
        }

        // 3. Built-in native Rust distributed collective execution (`gang-ring-worker` + Metal engine):
        //    First enforce Rank 0 single-node VRAM safety so we never OOM-load an oversized checkpoint
        //    onto Mac 0, because single-file weights are not split without `MLX_DISTRIBUTED_BIN`.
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
                return Ok(RunningEngine::follower(g.rank, ring_child));
            }

            let llama = LlamaServerBackend::new(self.audience);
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
        LlamaServerBackend::new(self.audience)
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
            soft_release_on_stop: self.soft_release_on_stop,
            ..RunningEngine::new(base_url, child)
        })
    }
}

pub fn build_engine_backend(kind: &EngineKind, audience: Audience) -> Box<dyn EngineBackend> {
    match kind {
        EngineKind::LlamaServer => Box::new(LlamaServerBackend::new(audience)),
        EngineKind::MistralRs => Box::new(MistralRsBackend::new()),
        EngineKind::Mlx => Box::new(MlxBackend::new(audience)),
        EngineKind::Splash => Box::new(SplashBackend::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::SpawnedLocalEngine;
    use neargpu_protocol::SpeculativeDecodingConfig;

    fn to_strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    /// Reads the file that a stand-in script moves into place. A follower counts as started when its
    /// process has lived for 250 ms, and on a busy machine the script can need longer to write it.
    async fn read_when_written(path: &Path) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(content) = tokio::fs::read_to_string(path).await {
                return content;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} was never written",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$RING_CONFIG\" \"$MISTRALRS_NO_NCCL\" > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"\nsleep 30\n",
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

        let dumped = read_when_written(&env_dump).await;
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
            "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n%s\\n' \"$MLX_HOSTFILE\" \"$MLX_RANK\" \"$MLX_WORLD_SIZE\" \"$MLX_DISTRIBUTED_BACKEND\" \"$JACCL_COORDINATOR\" \"$MLX_JACCL_COORDINATOR\" \"$MLX_IBV_DEVICES\" \"$*\" > \"{0}.tmp\" && mv \"{0}.tmp\" \"{0}\"\nsleep 30\n",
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
            audience: Audience::Clients,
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

        let dumped = read_when_written(&env_dump).await;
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
    async fn mlx_backend_enforces_rank0_oom_guard_for_a_single_weights_file() {
        let gang = GangBootstrapConfig {
            gang_id: "wrk-gang-oom".to_string(),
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

        // Oversized gang model (49152 MiB > Rank 0's 32768 MiB) without sharding runtime fails fast
        assert!(validate_unsharded_gang_vram_safety(49152, &gang, false).is_err());
        assert!(validate_unsharded_gang_vram_safety(49152, &gang, true).is_ok());
        assert!(validate_unsharded_gang_vram_safety(24576, &gang, false).is_ok());

        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-mlx-oom-test-{}", uuid::Uuid::new_v4()));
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
            audience: Audience::Clients,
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

    /// Runs the real starter on this machine, with a Python that finds small stand-ins for MLX and
    /// `mlx-lm` instead of the real ones. See `tests/mlx_stand_ins`.
    struct MlxTest {
        dir: PathBuf,
        ring_ports: [u16; 2],
    }

    impl MlxTest {
        async fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("ngpu-mlx-gang-test-{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(dir.join("weights"))
                .await
                .unwrap();
            let ring_ports = [
                find_free_local_port().unwrap(),
                find_free_local_port().unwrap(),
            ];
            Self { dir, ring_ports }
        }

        fn cfg() -> ModelEngineConfig {
            ModelEngineConfig {
                context_length: 4096,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                speculative_decoding: None,
                extra_args: vec!["--pipeline".to_string()],
            }
        }

        fn note(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.join("weights").join(name)).unwrap_or_default()
        }

        /// Starts one rank. `python_setup` runs in a shell before Python does.
        async fn start_rank(&self, rank: u32, python_setup: &str) -> Result<RunningEngine> {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;

            let stand_ins = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mlx_stand_ins");
            let python_bin = self.dir.join(format!("python-{rank}"));
            // -S hides an mlx-lm that is installed on this machine
            let script = format!(
                "#!/bin/sh\nexport PYTHONDONTWRITEBYTECODE=1 PYTHONPATH='{stand_ins}'\n{python_setup}\nexec python3 -S \"$@\"\n"
            );
            tokio::fs::write(&python_bin, script).await.unwrap();
            #[cfg(unix)]
            tokio::fs::set_permissions(&python_bin, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();

            let backend = MlxBackend {
                custom_runner_bin: None,
                mlx_python_bin: Some(python_bin),
                allow_unsharded_fallback: false,
                audience: Audience::Clients,
            };
            let weights = self.dir.join("weights");
            let cfg = Self::cfg();
            let peers = [0, 1].map(|rank| GangPeerSpec {
                rank,
                node_id: format!("mac-{rank}"),
                peer_addr: "127.0.0.1".to_string(),
                collective_port: self.ring_ports[rank as usize],
                vram_mb: 1024,
                rdma_device: None,
            });
            let gang = GangBootstrapConfig {
                gang_id: "wrk-gang-mlx-lm".to_string(),
                world_size: 2,
                rank,
                transport: GangTransport::Ring,
                coordinator_addr: format!("127.0.0.1:{}", self.ring_ports[0]),
                peers: peers.to_vec(),
            };
            let start = backend.start(
                "org/qwen-mlx",
                &weights,
                65536,
                &cfg,
                None,
                &[],
                Some(&gang),
                &self.dir,
            );
            tokio::time::timeout(Duration::from_secs(30), start)
                .await
                .expect("the start should have ended by now")
        }

        async fn start_gang(&self) -> [RunningEngine; 2] {
            let (head, follower) = tokio::join!(self.start_rank(0, ""), self.start_rank(1, ""));
            [head.unwrap(), follower.unwrap()]
        }

        async fn stop(self, engines: [RunningEngine; 2]) {
            for mut engine in engines {
                let _ = engine.child.kill().await;
            }
            let _ = tokio::fs::remove_dir_all(&self.dir).await;
        }
    }

    async fn post(
        engine: &RunningEngine,
        prompt: &str,
        max_tokens: u32,
        stream: bool,
    ) -> Result<reqwest::Response, reqwest::Error> {
        reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", engine.base_url))
            .json(&json!({"prompt": prompt, "max_tokens": max_tokens, "stream": stream}))
            .timeout(Duration::from_secs(10))
            .send()
            .await
    }

    async fn ask(engine: &RunningEngine, prompt: &str) -> String {
        let reply = post(engine, prompt, 3, false).await.unwrap();
        reply.text().await.unwrap()
    }

    #[tokio::test]
    async fn mlx_gang_starts_with_a_slow_python_and_answers_after_an_idle_gap() {
        let test = MlxTest::new().await;
        // One rank takes longer than the three seconds that a worker once gave Python to import MLX
        let (head, follower) =
            tokio::join!(test.start_rank(0, ""), test.start_rank(1, "sleep 3.5"),);
        let (head, mut follower) = (head.unwrap(), follower.unwrap());
        assert_eq!(follower.base_url, "gang-follower://rank-1");

        // Both ranks have loaded the model, under a path that is the model ID
        for rank in 0..2 {
            assert_eq!(test.note(&format!("rank-{rank}.loaded")), "\n");
        }
        let port = head.base_url.rsplit(':').next().unwrap();
        let args = "--model org/qwen-mlx --max-tokens 4096 --pipeline";
        assert_eq!(
            test.note("rank-0.args"),
            format!("{args} --host 127.0.0.1 --port {port}\n")
        );
        assert_eq!(test.note("rank-1.args"), format!("{args}\n"));

        assert_eq!(ask(&head, "before the gap").await, "t0 t1 t2 ");
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            follower.child.try_wait().unwrap().is_none(),
            "the follower must stay while no request arrives"
        );
        assert_eq!(ask(&head, "after the gap").await, "t0 t1 t2 ");
        test.stop([head, follower]).await;
    }

    #[tokio::test]
    async fn mlx_starter_imports_nothing_from_the_folder_it_lies_in() {
        // That folder is in the worker's cache, which can be in a folder that somebody else has
        // filled. Python looks there first, unless it has been told to leave the folder out.
        let test = MlxTest::new().await;
        let dir = test.dir.join("mlx-launcher");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        for module in ["inspect", "importlib", "json", "mlx", "mlx_lm"] {
            let planted = dir.join(format!("{module}.py"));
            tokio::fs::write(planted, "raise SystemExit('planted')")
                .await
                .unwrap();
        }
        let (head, follower) = tokio::join!(
            test.start_rank(0, ""),
            test.start_rank(1, "export PYTHONSAFEPATH=1")
        );
        let engines = [head.unwrap(), follower.unwrap()];
        assert_eq!(ask(&engines[0], "hello").await, "t0 t1 t2 ");
        test.stop(engines).await;
    }

    #[tokio::test]
    async fn mlx_gang_stops_every_rank_together_when_a_client_leaves() {
        // At 2 ms per token this reply would take over three minutes, so the ranks have to cut it short
        const TOO_LONG: u32 = 100_000;
        let test = MlxTest::new().await;
        let engines = test.start_gang().await;
        let head = &engines[0];

        // A client that leaves in the middle of a streamed reply
        let mut streamed = post(head, "streamed", TOO_LONG, true).await.unwrap();
        for _ in 0..3 {
            assert!(streamed.chunk().await.unwrap().is_some());
        }

        // Another client gives up while it waits for that reply to finish
        let give_up = Duration::from_millis(300);
        let queued = tokio::time::timeout(give_up, post(head, "queued", TOO_LONG, false)).await;
        assert!(queued.is_err());
        drop(streamed);
        assert_eq!(ask(head, "after streamed").await, "t0 t1 t2 ");

        // A client that leaves before a reply that is not streamed
        let whole = tokio::time::timeout(give_up, post(head, "whole", TOO_LONG, false)).await;
        assert!(whole.is_err());
        assert_eq!(ask(head, "after whole").await, "t0 t1 t2 ");

        // Both ranks worked on the same requests
        let started = "streamed\nqueued\nafter streamed\nwhole\nafter whole\n";
        for rank in 0..2 {
            assert_eq!(test.note(&format!("rank-{rank}.started")), started);
        }
        test.stop(engines).await;
    }

    #[tokio::test]
    async fn mlx_gang_that_fails_exits_and_says_why() {
        // A model that mlx-lm cannot split. The reason has two lines, and the report needs only one.
        let test = MlxTest::new().await;
        let marker = test.dir.join("weights/unsplittable");
        tokio::fs::write(&marker, "").await.unwrap();
        let (head, follower) = tokio::join!(test.start_rank(0, ""), test.start_rank(1, ""));
        for start in [head, follower] {
            assert_eq!(
                start.err().unwrap().to_string(),
                "mlx-lm's server stopped (exit status: 1): ValueError: this model cannot be split"
            );
        }

        // A failure after the start ends the process too, instead of leaving a server without a model
        tokio::fs::remove_file(&marker).await.unwrap();
        let engines = test.start_gang().await;
        assert!(
            post(&engines[0], "break the engine", 3, false)
                .await
                .is_err()
        );
        for engine in engines {
            let mut engine = SpawnedLocalEngine::from_running(engine);
            let exit = tokio::time::timeout(Duration::from_secs(5), engine.exited()).await;
            assert_eq!(
                exit.unwrap(),
                "the engine stopped (exit status: 1): RuntimeError: out of memory"
            );
        }
        let _ = tokio::fs::remove_dir_all(&test.dir).await;
    }

    /// How `llama-server` with this output names the cause of its end.
    async fn cause_of(output: impl Into<Vec<u8>>, raw_status: i32) -> Option<String> {
        use std::os::unix::process::ExitStatusExt;

        let output = std::io::Cursor::new(output.into());
        let mut tail = StderrTail::copy(output, tokio::io::sink(), Audience::Operator);
        tail.cause(ExitStatus::from_raw(raw_status)).await
    }

    /// Recorded with llama.cpp 1.2.0 on a Mac.
    #[tokio::test]
    async fn llama_server_names_the_cause_in_its_first_lines_about_an_error() {
        for (output, first, lines) in [
            (
                include_str!("../tests/llama_server_output/model_cut_off.txt"),
                "0.00.392.414 E llama_model_load: error loading model: tensor 'token_embd.weight' data \
                 is not within the file bounds, model is corrupted or incomplete",
                3,
            ),
            (
                include_str!("../tests/llama_server_output/not_a_model.txt"),
                "0.00.193.607 E gguf_init_from_reader: invalid magic characters: 'this', expected \
                 'GGUF'",
                3,
            ),
            (
                include_str!("../tests/llama_server_output/too_little_memory.txt"),
                "0.03.575.403 E ggml_metal_buffer_init: error: failed to allocate buffer, size = \
                 117187.50 MiB",
                3,
            ),
            (
                include_str!("../tests/llama_server_output/unknown_flag.txt"),
                "error: invalid argument: --no-such-flag",
                1,
            ),
            (
                include_str!("../tests/llama_server_output/flag_without_a_number.txt"),
                "error while handling argument \"--ctx-size\": stoi: no conversion",
                1,
            ),
        ] {
            let cause = cause_of(output, 1 << 8).await.unwrap();
            let named: Vec<&str> = cause.split("; ").collect();
            assert_eq!((named[0], named.len()), (first, lines), "{cause}");
        }
    }

    #[tokio::test]
    async fn the_cause_is_found_whatever_else_llama_server_writes() {
        const EXITED: i32 = 1 << 8;
        const ABORTED: i32 = 6;
        const KILLED: i32 = 9;
        let layers = "load_tensors: one more layer\n".repeat(5000);
        let backtrace = "0   libggml-base.dylib   0x0000000104c1a2b4\n".repeat(150);
        let assertion = "ggml.c:42: GGML_ASSERT(size > 0) failed";
        let crash = format!("{layers}{assertion}\n{backtrace}");
        let exception = "terminate called after throwing an instance of 'std::runtime_error'";
        let exception_on_linux = format!("{layers}{exception}\n  what():  no such layer\n");
        for (output, status, cause) in [
            (crash.as_str(), ABORTED, Some(assertion)),
            (
                exception_on_linux.as_str(),
                ABORTED,
                Some(format!("{exception}; what():  no such layer")).as_deref(),
            ),
            (
                "0.1 I failed: 0\n0.2 W it failed to fit\n0.3 E out of memory\n0.4 I the end",
                EXITED,
                Some("0.3 E out of memory"),
            ),
            // Nothing sounds like an error, so it is the last line of a process that has ended by itself
            (
                layers.as_str(),
                EXITED,
                Some("load_tensors: one more layer"),
            ),
            (layers.as_str(), KILLED, None),
            ("E out of memory\nloading", KILLED, Some("E out of memory")),
            (" \n\n", EXITED, None),
            ("", EXITED, None),
        ] {
            assert_eq!(cause_of(output, status).await.as_deref(), cause);
        }

        let long = "x".repeat(5000);
        assert_eq!(cause_of(long, EXITED).await, Some("x".repeat(400)));
    }

    #[tokio::test]
    async fn a_line_without_an_end_is_passed_on_in_pieces() {
        let (mut engine, stderr) = tokio::io::duplex(1024);
        let (log, mut our_log) = tokio::io::duplex(1024);
        let _tail = StderrTail::copy(stderr, log, Audience::Operator);
        let output = vec![b'.'; 80 * 1024];
        let mut passed_on = vec![0; output.len()];
        let arrives = async {
            tokio::join!(
                engine.write_all(&output),
                our_log.read_exact(&mut passed_on)
            )
            .1
        };
        let arrived = tokio::time::timeout(Duration::from_secs(5), arrives).await;
        arrived.expect("something was held back").unwrap();
        assert_eq!(passed_on, output);
    }

    #[tokio::test]
    async fn an_exit_is_described_with_the_last_line_if_that_can_be_the_reason() {
        use std::os::unix::process::ExitStatusExt;

        for (raw_status, expected) in [
            (3 << 8, "stopped (exit status: 3): out of memory"),
            (6, "stopped (signal: 6 (SIGABRT)): out of memory"),
            (9, "stopped (signal: 9 (SIGKILL))"),
            (11, "stopped (signal: 11 (SIGSEGV))"),
        ] {
            let mut engine = Command::new("/bin/sh")
                .args(["-c", "echo loading >&2; echo out of memory >&2; echo >&2"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = engine.stderr.take().unwrap();
            engine.wait().await.unwrap();
            // The engine has ended, and none of its output has been read yet
            let mut tail = StderrTail::follow(stderr, Audience::Clients);
            let status = ExitStatus::from_raw(raw_status);
            assert_eq!(describe_exit(status, Some(&mut tail)).await, expected);
        }
        // Clients must not read what `llama-server` writes
        let output = "error in '/Users/me/model.gguf'".as_bytes();
        let mut tail = StderrTail::copy(output, tokio::io::sink(), Audience::Operator);
        let status = describe_exit(ExitStatus::from_raw(3 << 8), Some(&mut tail)).await;
        assert_eq!(status, "stopped (exit status: 3)");
    }

    #[tokio::test]
    async fn mlx_model_folder_needs_a_python_with_a_recent_mlx_lm() {
        let test = MlxTest::new().await;
        let old = test.dir.join("old");
        let package = old.join("mlx_lm-0.31.9.dist-info");
        tokio::fs::create_dir_all(&package).await.unwrap();
        tokio::fs::write(package.join("METADATA"), "Name: mlx-lm\nVersion: 0.31.9\n")
            .await
            .unwrap();
        let old_first = format!("PYTHONPATH='{}':$PYTHONPATH", old.display());

        for (python_setup, expected) in [
            ("unset PYTHONPATH", "mlx-lm is not installed for "),
            (old_first.as_str(), "mlx-lm 0.31.9 of "),
        ] {
            let err = test.start_rank(0, python_setup).await.err().unwrap();
            let err = err.to_string();
            assert!(err.contains(expected), "{err}");
            assert!(err.contains("install version 0.32 or later"), "{err}");
        }

        let backend = MlxBackend {
            custom_runner_bin: None,
            mlx_python_bin: Some(test.dir.join("no-python")),
            allow_unsharded_fallback: false,
            audience: Audience::Clients,
        };
        let cfg = MlxTest::cfg();
        for (model_id, expected) in [
            (
                "qwen-mlx",
                "point MLX_PYTHON_BIN at a Python that has mlx-lm",
            ),
            ("../qwen-mlx", "cannot be used as a file name"),
        ] {
            let err = backend
                .start_mlx_lm_server(model_id, &test.dir.join("weights"), &cfg, None, &test.dir)
                .await
                .err()
                .unwrap();
            assert!(err.to_string().contains(expected), "{err}");
        }
        let _ = tokio::fs::remove_dir_all(&test.dir).await;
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
from http.server import BaseHTTPRequestHandler
from socketserver import ThreadingTCPServer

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

# Not an HTTPServer: it looks up its own name first, and GitHub's Macs take half a minute for that
srv = ThreadingTCPServer(("127.0.0.1", port), H)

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
