mod engine;
mod s3_sync;

use anyhow::{Context, Result, anyhow};
use engine::build_engine_backend;
use neargpu_protocol::{NodeHeartbeatRequest, NodeRegistrationRequest, WorkerBootstrapPayload};
use std::{path::PathBuf, time::Duration};
use tracing::{info, warn};
use uuid::Uuid;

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
        return s3_sync::seed_file_to_s3(
            &PathBuf::from(local_path),
            s3_uri,
            endpoint,
            region,
        )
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

    // 1. Pull weights from S3 (`aws/aws-emulator` offline, R2, or AWS S3)
    let weights_path = s3_sync::ensure_weights_from_s3(
        &bootstrap.s3_uri,
        bootstrap.s3_endpoint_url.clone(),
        bootstrap.s3_region.clone(),
        &cache_dir,
    )
    .await?;

    // 2. Boot local inference engine (`llama-server` or `mistral.rs`)
    let backend = build_engine_backend(&bootstrap.engine);
    let mut running = backend
        .start(&bootstrap.model_id, &weights_path, &bootstrap.engine_config)
        .await?;

    // 3. Register outbound with Rust Gateway internal control plane
    let http = reqwest::Client::new();
    let reg_url = format!(
        "{}/internal/nodes/register",
        bootstrap.gateway_control_url.trim_end_matches('/')
    );
    http.post(&reg_url)
        .json(&NodeRegistrationRequest {
            worker_id: worker_id.clone(),
            provider_instance_id: provider_instance_id.clone(),
            deployment_id: bootstrap.deployment_id.clone(),
            model_id: bootstrap.model_id.clone(),
            inference_base_url: running.base_url.clone(),
            join_token: bootstrap.join_token.clone(),
        })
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
                let _ = http.post(&hb_url).json(&NodeHeartbeatRequest {
                    worker_id: worker_id.clone(),
                    model_id: bootstrap.model_id.clone(),
                    active_requests: 0,
                }).send().await;
            }
        }
    }

    Ok(())
}
