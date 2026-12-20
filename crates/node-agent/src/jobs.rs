use crate::s3_sync;
use anyhow::{Context, Result, anyhow};
use neargpu_protocol::{AdaptationJobKind, AdaptationJobSpec, ProviderRuntimeCredentials};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;
use tracing::info;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct AdaptationRuntimeOptions {
    pub cache_dir: PathBuf,
    pub imatrix_bin: PathBuf,
    pub quantize_bin: PathBuf,
    pub finetune_bin: PathBuf,
}

fn default_llama_tool_bin(env_key: &str, name: &str) -> PathBuf {
    if let Ok(val) = std::env::var(env_key) {
        if !val.trim().is_empty() {
            return PathBuf::from(val);
        }
    }
    let brew = format!("/opt/homebrew/bin/{name}");
    if Path::new(&brew).exists() {
        return PathBuf::from(brew);
    }
    let container = format!("/app/{name}");
    if Path::new(&container).exists() {
        return PathBuf::from(container);
    }
    PathBuf::from(name)
}

impl AdaptationRuntimeOptions {
    pub fn from_env() -> Self {
        let cache_dir = PathBuf::from(
            std::env::var("WORKER_CACHE_DIR").unwrap_or_else(|_| ".data/worker-cache".to_string()),
        );
        Self {
            cache_dir,
            imatrix_bin: default_llama_tool_bin("LLAMA_IMATRIX_BIN", "llama-imatrix"),
            quantize_bin: default_llama_tool_bin("LLAMA_QUANTIZE_BIN", "llama-quantize"),
            finetune_bin: default_llama_tool_bin("LLAMA_FINETUNE_BIN", "llama-finetune"),
        }
    }
}

pub async fn load_job_spec_from_arg(arg: &str) -> Result<AdaptationJobSpec> {
    let trimmed = arg.trim();
    let raw_json = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        tokio::fs::read_to_string(trimmed)
            .await
            .with_context(|| format!("failed reading adaptation job spec file '{trimmed}'"))?
    };
    serde_json::from_str(&raw_json).context("invalid AdaptationJobSpec JSON")
}

pub fn build_imatrix_args(
    base_weights: &Path,
    dataset_path: &Path,
    output_imatrix: &Path,
    chunks: Option<u32>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-m".into(),
        base_weights.as_os_str().to_os_string(),
        "-f".into(),
        dataset_path.as_os_str().to_os_string(),
        "-o".into(),
        output_imatrix.as_os_str().to_os_string(),
        "--no-ppl".into(),
    ];
    if let Some(n) = chunks {
        args.push("--chunks".into());
        args.push(n.to_string().into());
    }
    args
}

pub fn build_quantize_args(
    base_weights: &Path,
    imatrix_path: &Path,
    output_weights: &Path,
    target_quant: &str,
    allow_requantize: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if allow_requantize {
        args.push("--allow-requantize".into());
    }
    args.push("--imatrix".into());
    args.push(imatrix_path.as_os_str().to_os_string());
    args.push(base_weights.as_os_str().to_os_string());
    args.push(output_weights.as_os_str().to_os_string());
    args.push(target_quant.into());
    args
}

pub fn build_finetune_args(
    base_weights: &Path,
    dataset_path: &Path,
    output_weights: &Path,
    epochs: Option<u32>,
    learning_rate: Option<f64>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-m".into(),
        base_weights.as_os_str().to_os_string(),
        "-f".into(),
        dataset_path.as_os_str().to_os_string(),
        "-o".into(),
        output_weights.as_os_str().to_os_string(),
    ];
    if let Some(ep) = epochs {
        args.push("--epochs".into());
        args.push(ep.to_string().into());
    }
    if let Some(lr) = learning_rate {
        args.push("-lr".into());
        args.push(lr.to_string().into());
    }
    args
}

async fn resolve_input_path(
    uri_or_path: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
    cache_dir: &Path,
) -> Result<PathBuf> {
    if uri_or_path.starts_with("s3://") {
        return s3_sync::ensure_artifact_from_s3(
            uri_or_path,
            endpoint_url,
            region,
            runtime_s3_creds,
            cache_dir,
        )
        .await;
    }

    let local_str = uri_or_path.strip_prefix("file://").unwrap_or(uri_or_path);
    let path = PathBuf::from(local_str);
    tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("missing local input file '{}'", path.display()))?;
    Ok(path)
}

async fn publish_output_artifact(
    local_artifact: &Path,
    output_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<()> {
    if output_uri.starts_with("s3://") {
        return s3_sync::seed_file_to_s3_with_credentials(
            local_artifact,
            output_uri,
            endpoint_url,
            region,
            runtime_s3_creds,
        )
        .await;
    }

    let dest_str = output_uri.strip_prefix("file://").unwrap_or(output_uri);
    let dest = PathBuf::from(dest_str);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::copy(local_artifact, &dest).await?;
    Ok(())
}

async fn run_checked_tool(bin: &Path, args: &[OsString], step_name: &str) -> Result<()> {
    info!(
        step = step_name,
        bin = %bin.display(),
        "executing adaptation binary"
    );
    let status = Command::new(bin)
        .args(args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .with_context(|| format!("failed spawning {} ({step_name})", bin.display()))?;
    if !status.success() {
        return Err(anyhow!(
            "{step_name} ({}) exited with non-zero status {status}",
            bin.display()
        ));
    }
    Ok(())
}

pub async fn execute_adaptation_job(
    spec: &AdaptationJobSpec,
    opts: &AdaptationRuntimeOptions,
) -> Result<()> {
    let endpoint_url = spec
        .s3_endpoint_url
        .clone()
        .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok());
    let region = spec
        .s3_region
        .clone()
        .or_else(|| std::env::var("AWS_REGION").ok())
        .unwrap_or_else(|| "us-east-1".to_string());
    let runtime_s3_creds = match (&spec.s3_access_key_id, &spec.s3_secret_access_key) {
        (Some(id), Some(secret)) => Some(ProviderRuntimeCredentials {
            s3_access_key_id: Some(id.clone()),
            s3_secret_access_key: Some(secret.clone()),
            s3_endpoint_url: endpoint_url.clone(),
            s3_region: Some(region.clone()),
            ..Default::default()
        }),
        _ => None,
    };

    let base_path = resolve_input_path(
        &spec.base_s3_uri,
        endpoint_url.clone(),
        region.clone(),
        runtime_s3_creds.as_ref(),
        &opts.cache_dir,
    )
    .await
    .context("failed resolving base model weights for adaptation job")?;

    let dataset_path = resolve_input_path(
        &spec.dataset_s3_uri,
        endpoint_url.clone(),
        region.clone(),
        runtime_s3_creds.as_ref(),
        &opts.cache_dir,
    )
    .await
    .context("failed resolving calibration/training dataset for adaptation job")?;

    let job_slug = spec
        .id
        .as_deref()
        .unwrap_or("adapt")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let work_dir = opts
        .cache_dir
        .join("jobs")
        .join(format!("{job_slug}-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&work_dir).await?;

    let job_res: Result<()> = async {
        match spec.kind {
            AdaptationJobKind::ImatrixQuantize => {
                let target_quant = spec
                    .target_quant
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow!("imatrix-quantize job requires non-empty targetQuant")
                    })?;

                let imatrix_path = work_dir.join("imatrix.gguf");
                let imatrix_args = build_imatrix_args(
                    &base_path,
                    &dataset_path,
                    &imatrix_path,
                    spec.params.chunks,
                );
                run_checked_tool(&opts.imatrix_bin, &imatrix_args, "llama-imatrix").await?;
                tokio::fs::metadata(&imatrix_path)
                    .await
                    .context("llama-imatrix did not produce imatrix.gguf output")?;

                let quantized_path = work_dir.join(format!("adapted-{target_quant}.gguf"));
                let quant_args = build_quantize_args(
                    &base_path,
                    &imatrix_path,
                    &quantized_path,
                    target_quant,
                    spec.params.allow_requantize.unwrap_or(false),
                );
                run_checked_tool(&opts.quantize_bin, &quant_args, "llama-quantize").await?;
                tokio::fs::metadata(&quantized_path)
                    .await
                    .context("llama-quantize did not produce quantized .gguf output")?;

                publish_output_artifact(
                    &quantized_path,
                    &spec.output_s3_uri,
                    endpoint_url,
                    region,
                    runtime_s3_creds.as_ref(),
                )
                .await?;
            }
            AdaptationJobKind::Finetune => {
                let finetuned_path = work_dir.join("adapted-finetuned.gguf");
                let finetune_args = build_finetune_args(
                    &base_path,
                    &dataset_path,
                    &finetuned_path,
                    spec.params.epochs,
                    spec.params.learning_rate,
                );
                run_checked_tool(&opts.finetune_bin, &finetune_args, "llama-finetune").await?;
                tokio::fs::metadata(&finetuned_path)
                    .await
                    .context("llama-finetune did not produce output .gguf artifact")?;

                publish_output_artifact(
                    &finetuned_path,
                    &spec.output_s3_uri,
                    endpoint_url,
                    region,
                    runtime_s3_creds.as_ref(),
                )
                .await?;
            }
        }
        Ok(())
    }
    .await;

    let _ = tokio::fs::remove_dir_all(&work_dir).await;
    job_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use neargpu_protocol::AdaptationJobParams;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn spawn_in_memory_s3_server() -> (String, Arc<Mutex<HashMap<String, Vec<u8>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let store_bg = Arc::clone(&store);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let s = Arc::clone(&store_bg);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };

                    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head_str.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let raw_path = parts.next().unwrap_or("/");
                    let path = raw_path.split('?').next().unwrap_or("/");

                    let content_len: usize = lines
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                v.trim().parse().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);

                    while buf.len() < header_end + content_len {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body = buf[header_end..(header_end + content_len).min(buf.len())].to_vec();

                    match method {
                        "PUT" => {
                            let trimmed = path.trim_start_matches('/');
                            if trimmed.contains('/') {
                                s.lock().unwrap().insert(trimmed.to_string(), body);
                            }
                            let resp = "HTTP/1.1 200 OK\r\nETag: \"mock-etag\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        "GET" => {
                            let trimmed = path.trim_start_matches('/');
                            let found = s.lock().unwrap().get(trimmed).cloned();
                            if let Some(bytes) = found {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    bytes.len()
                                );
                                let _ = sock.write_all(head.as_bytes()).await;
                                let _ = sock.write_all(&bytes).await;
                            } else {
                                let err_xml = "<Error><Code>NoSuchKey</Code></Error>";
                                let head = format!(
                                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    err_xml.len(),
                                    err_xml
                                );
                                let _ = sock.write_all(head.as_bytes()).await;
                            }
                        }
                        _ => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        (format!("http://{addr}"), store)
    }

    #[cfg(unix)]
    async fn write_executable_script(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::write(path, contents).await.unwrap();
        let mut perms = tokio::fs::metadata(path).await.unwrap().permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(path, perms).await.unwrap();
    }

    #[test]
    fn builds_imatrix_quantize_and_finetune_cli_arguments() {
        let im_args: Vec<String> = build_imatrix_args(
            Path::new("/w/base.gguf"),
            Path::new("/w/calib.txt"),
            Path::new("/w/imatrix.gguf"),
            Some(12),
        )
        .into_iter()
        .map(|s| s.into_string().unwrap())
        .collect();
        assert_eq!(
            im_args,
            vec![
                "-m",
                "/w/base.gguf",
                "-f",
                "/w/calib.txt",
                "-o",
                "/w/imatrix.gguf",
                "--no-ppl",
                "--chunks",
                "12"
            ]
        );

        let q_args: Vec<String> = build_quantize_args(
            Path::new("/w/base.gguf"),
            Path::new("/w/imatrix.gguf"),
            Path::new("/w/out.gguf"),
            "Q4_K_M",
            true,
        )
        .into_iter()
        .map(|s| s.into_string().unwrap())
        .collect();
        assert_eq!(
            q_args,
            vec![
                "--allow-requantize",
                "--imatrix",
                "/w/imatrix.gguf",
                "/w/base.gguf",
                "/w/out.gguf",
                "Q4_K_M"
            ]
        );

        let ft_args: Vec<String> = build_finetune_args(
            Path::new("/w/base.gguf"),
            Path::new("/w/train.txt"),
            Path::new("/w/ft.gguf"),
            Some(3),
            Some(1e-5),
        )
        .into_iter()
        .map(|s| s.into_string().unwrap())
        .collect();
        assert_eq!(
            ft_args,
            vec![
                "-m",
                "/w/base.gguf",
                "-f",
                "/w/train.txt",
                "-o",
                "/w/ft.gguf",
                "--epochs",
                "3",
                "-lr",
                "0.00001"
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn executes_imatrix_quantize_and_finetune_jobs_and_uploads_sharded_outputs_to_s3() {
        let (s3_endpoint, s3_store) = spawn_in_memory_s3_server().await;
        let tmp_root = std::env::temp_dir().join(format!("ngpu-jobs-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_root).await.unwrap();

        let creds = ProviderRuntimeCredentials {
            s3_access_key_id: Some("test".to_string()),
            s3_secret_access_key: Some("test".to_string()),
            s3_endpoint_url: Some(s3_endpoint.clone()),
            s3_region: Some("us-east-1".to_string()),
            ..Default::default()
        };

        // Seed sharded base model into mock S3 and store raw unsharded calibration corpus
        let local_base = tmp_root.join("base-source.gguf");
        tokio::fs::write(&local_base, b"GGUF-BASE-WEIGHTS-0123456789")
            .await
            .unwrap();
        s3_sync::seed_file_to_s3_with_credentials(
            &local_base,
            "s3://inference-weights/models/base.gguf",
            Some(s3_endpoint.clone()),
            "us-east-1".to_string(),
            Some(&creds),
        )
        .await
        .unwrap();
        s3_store.lock().unwrap().insert(
            "inference-weights/corpora/calib.txt".to_string(),
            b"fn calibrate() -> u32 { 42 }\n".to_vec(),
        );

        let imatrix_bin = tmp_root.join("mock-imatrix.sh");
        write_executable_script(
            &imatrix_bin,
            r#"#!/usr/bin/env bash
set -euo pipefail
out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf "IMATRIX-STATS" > "$out"
"#,
        )
        .await;

        let quantize_bin = tmp_root.join("mock-quantize.sh");
        write_executable_script(
            &quantize_bin,
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == "--allow-requantize" ]]; then shift; fi
[[ "$1" == "--imatrix" ]]
imatrix_file="$2"
base_file="$3"
out_file="$4"
qtype="$5"
cat "$base_file" "$imatrix_file" > "$out_file"
printf -- "-QUANTIZED-%s" "$qtype" >> "$out_file"
"#,
        )
        .await;

        let finetune_bin = tmp_root.join("mock-finetune.sh");
        write_executable_script(
            &finetune_bin,
            r#"#!/usr/bin/env bash
set -euo pipefail
base=""
dataset=""
out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -m) base="$2"; shift 2 ;;
    -f) dataset="$2"; shift 2 ;;
    -o) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
cat "$base" "$dataset" > "$out"
printf -- "-FINETUNED" >> "$out"
"#,
        )
        .await;

        let opts = AdaptationRuntimeOptions {
            cache_dir: tmp_root.join("worker-cache"),
            imatrix_bin,
            quantize_bin,
            finetune_bin,
        };

        let quant_spec = AdaptationJobSpec {
            id: Some("job-quant-1".to_string()),
            kind: AdaptationJobKind::ImatrixQuantize,
            base_s3_uri: "s3://inference-weights/models/base.gguf".to_string(),
            dataset_s3_uri: "s3://inference-weights/corpora/calib.txt".to_string(),
            output_s3_uri: "s3://inference-weights/adapted/qwen-imatrix-q4km.gguf".to_string(),
            target_quant: Some("Q4_K_M".to_string()),
            params: AdaptationJobParams {
                chunks: Some(4),
                allow_requantize: Some(true),
                ..Default::default()
            },
            s3_endpoint_url: Some(s3_endpoint.clone()),
            s3_region: Some("us-east-1".to_string()),
            s3_access_key_id: Some("test".to_string()),
            s3_secret_access_key: Some("test".to_string()),
        };
        execute_adaptation_job(&quant_spec, &opts).await.unwrap();

        let verify_dir = tmp_root.join("verify-cache");
        let pulled_quant = s3_sync::ensure_weights_from_s3(
            "s3://inference-weights/adapted/qwen-imatrix-q4km.gguf",
            Some(s3_endpoint.clone()),
            "us-east-1".to_string(),
            Some(&creds),
            &verify_dir,
        )
        .await
        .unwrap();
        let quant_bytes = tokio::fs::read_to_string(&pulled_quant).await.unwrap();
        assert_eq!(
            quant_bytes,
            "GGUF-BASE-WEIGHTS-0123456789IMATRIX-STATS-QUANTIZED-Q4_K_M"
        );

        let finetune_spec = AdaptationJobSpec {
            id: Some("job-ft-1".to_string()),
            kind: AdaptationJobKind::Finetune,
            base_s3_uri: "s3://inference-weights/models/base.gguf".to_string(),
            dataset_s3_uri: "s3://inference-weights/corpora/calib.txt".to_string(),
            output_s3_uri: "s3://inference-weights/adapted/qwen-finetuned.gguf".to_string(),
            target_quant: None,
            params: AdaptationJobParams {
                epochs: Some(2),
                learning_rate: Some(1e-5),
                ..Default::default()
            },
            s3_endpoint_url: Some(s3_endpoint.clone()),
            s3_region: Some("us-east-1".to_string()),
            s3_access_key_id: Some("test".to_string()),
            s3_secret_access_key: Some("test".to_string()),
        };
        execute_adaptation_job(&finetune_spec, &opts).await.unwrap();

        let pulled_ft = s3_sync::ensure_weights_from_s3(
            "s3://inference-weights/adapted/qwen-finetuned.gguf",
            Some(s3_endpoint),
            "us-east-1".to_string(),
            Some(&creds),
            &verify_dir,
        )
        .await
        .unwrap();
        let ft_bytes = tokio::fs::read_to_string(&pulled_ft).await.unwrap();
        assert!(ft_bytes.ends_with("-FINETUNED"));

        let _ = tokio::fs::remove_dir_all(&tmp_root).await;
    }
}
