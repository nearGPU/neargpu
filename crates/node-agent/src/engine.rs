use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{EngineKind, ModelEngineConfig};
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};
use tracing::info;

pub struct RunningEngine {
    pub base_url: String,
    pub child: Child,
}

#[async_trait]
pub trait EngineBackend: Send + Sync {
    async fn start(
        &self,
        model_id: &str,
        weights_path: &Path,
        cfg: &ModelEngineConfig,
    ) -> Result<RunningEngine>;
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
        if let Ok(resp) = client.get(url).send().await {
            if resp.status().is_success() {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("timed out waiting for engine readiness at {url}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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
    ) -> Result<RunningEngine> {
        let port = find_free_local_port()?;
        let mut cmd = Command::new(&self.binary_path);
        cmd.arg("-m")
            .arg(weights_path)
            .arg("--alias")
            .arg(model_id)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("-c")
            .arg(cfg.context_length.to_string())
            .arg("-ngl")
            .arg("99")
            .arg("--cache-reuse")
            .arg(cfg.cache_reuse_tokens.to_string());

        if cfg.tool_call_grammar {
            cmd.arg("--jinja");
        }
        for extra in &cfg.extra_args {
            cmd.arg(extra);
        }

        cmd.stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        info!(
            bin = %self.binary_path.display(),
            port = port,
            weights = %weights_path.display(),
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
        Ok(RunningEngine { base_url, child })
    }
}

/// 100% Pure Rust `mistral.rs` (`mistralrs`) backend supporting `.safetensors` & `.gguf` on Metal/CUDA.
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
    ) -> Result<RunningEngine> {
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

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning {}", self.binary_path.display()))?;
        let base_url = format!("http://127.0.0.1:{port}");
        wait_for_http_ready(
            &format!("{base_url}/v1/models"),
            &mut child,
            Duration::from_secs(120),
        )
        .await?;

        Ok(RunningEngine { base_url, child })
    }
}

pub fn build_engine_backend(kind: &EngineKind) -> Box<dyn EngineBackend> {
    match kind {
        EngineKind::LlamaServer => Box::new(LlamaServerBackend::new()),
        EngineKind::MistralRs => Box::new(MistralRsBackend::new()),
    }
}
