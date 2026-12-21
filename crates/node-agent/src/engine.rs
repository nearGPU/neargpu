use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{EngineKind, ModelEngineConfig, SpeculativeDecodingMode};
use std::{
    ffi::OsString,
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
        draft_weights_path: Option<&Path>,
        lora_mounts: &[(PathBuf, f64)],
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
            SpeculativeDecodingMode::DraftSimple | SpeculativeDecodingMode::DraftEagle3 => {
                let mode_str = match spec.mode {
                    SpeculativeDecodingMode::DraftSimple => "draft-simple",
                    SpeculativeDecodingMode::DraftEagle3 => "draft-eagle3",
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
        Ok(RunningEngine { base_url, child })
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
        EngineKind::MistralRs | EngineKind::Mlx => Box::new(MistralRsBackend::new()),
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
}
