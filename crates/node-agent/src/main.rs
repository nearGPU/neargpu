mod engine;
mod s3_sync;

use anyhow::{Context, Result, anyhow};
use engine::build_engine_backend;
use neargpu_protocol::{
    NodeHeartbeatRequest, NodeRegistrationRequest, ProviderRuntimeCredentials,
    WorkerBootstrapPayload,
};
use std::{path::PathBuf, time::Duration};
use tracing::{info, warn};
use uuid::Uuid;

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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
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

    let bootstrap_raw = std::env::var("WORKER_BOOTSTRAP_JSON")
        .context("missing WORKER_BOOTSTRAP_JSON env var")?;
    let bootstrap: WorkerBootstrapPayload =
        serde_json::from_str(&bootstrap_raw).context("invalid WORKER_BOOTSTRAP_JSON")?;
    let provider_instance_id = std::env::var("PROVIDER_INSTANCE_ID")
        .unwrap_or_else(|_| format!("local-{}", Uuid::new_v4()));
    let worker_id = format!("wrk-{}", Uuid::new_v4());

    let cache_dir = PathBuf::from(
        std::env::var("WORKER_CACHE_DIR").unwrap_or_else(|_| ".data/worker-cache".to_string()),
    );

    // 1. Pull weights from S3 (`aws/aws-emulator` offline, Cloudflare R2, or AWS S3)
    let runtime_s3_creds = build_s3_credentials_override(&bootstrap);
    let weights_path = s3_sync::ensure_weights_from_s3(
        &bootstrap.s3_uri,
        bootstrap.s3_endpoint_url.clone(),
        bootstrap.s3_region.clone(),
        runtime_s3_creds.as_ref(),
        &cache_dir,
    )
    .await?;

    // 2. Boot local inference engine (`llama-server` or `mistral.rs`)
    let backend = build_engine_backend(&bootstrap.engine);
    let mut running = backend
        .start(&bootstrap.model_id, &weights_path, &bootstrap.engine_config)
        .await?;

    // 3. Register outbound with Rust Gateway control plane (sending `x-cluster-token` when configured)
    let http = reqwest::Client::new();
    let reg_url = format!(
        "{}/internal/nodes/register",
        bootstrap.gateway_control_url.trim_end_matches('/')
    );
    let mut reg_req = http.post(&reg_url).json(&NodeRegistrationRequest {
        worker_id: worker_id.clone(),
        provider_instance_id: provider_instance_id.clone(),
        deployment_id: bootstrap.deployment_id.clone(),
        model_id: bootstrap.model_id.clone(),
        inference_base_url: running.base_url.clone(),
        join_token: bootstrap.join_token.clone(),
    });
    if let Some(ref cluster_tok) = bootstrap.cluster_token {
        reg_req = reg_req.header("x-cluster-token", cluster_tok);
    }

    reg_req
        .send()
        .await
        .context("failed registering worker with gateway")?
        .error_for_status()
        .context("gateway rejected worker registration")?;

    info!(
        worker_id = %worker_id,
        instance_id = %provider_instance_id,
        model_id = %bootstrap.model_id,
        inference_base_url = %running.base_url,
        "registered READY worker with gateway"
    );

    // 4. Heartbeat until SIGINT/SIGTERM or child engine exits
    let hb_url = format!(
        "{}/internal/nodes/heartbeat",
        bootstrap.gateway_control_url.trim_end_matches('/')
    );
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!(worker_id = %worker_id, "received shutdown signal, stopping engine");
                let _ = running.child.kill().await;
                break;
            }
            status = running.child.wait() => {
                warn!(worker_id = %worker_id, ?status, "inference engine exited");
                break;
            }
            _ = interval.tick() => {
                let mut hb_req = http.post(&hb_url).json(&NodeHeartbeatRequest {
                    worker_id: worker_id.clone(),
                    model_id: bootstrap.model_id.clone(),
                    active_requests: 0,
                });
                if let Some(ref cluster_tok) = bootstrap.cluster_token {
                    hb_req = hb_req.header("x-cluster-token", cluster_tok);
                }
                let _ = hb_req.send().await;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neargpu_protocol::{EngineKind, ModelEngineConfig};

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
            engine_config: ModelEngineConfig {
                context_length: 32768,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                extra_args: vec![],
            },
            gateway_control_url: "https://gw.example.com".to_string(),
            join_token: "tok-1".to_string(),
            cluster_token: Some("cluster-1".to_string()),
        };

        let creds = build_s3_credentials_override(&bootstrap).unwrap();
        assert_eq!(creds.s3_access_key_id.as_deref(), Some("r2-id"));
        assert_eq!(creds.s3_secret_access_key.as_deref(), Some("r2-sec"));

        bootstrap.s3_access_key_id = None;
        assert!(build_s3_credentials_override(&bootstrap).is_none());
    }
}
