use anyhow::{Context, Result};
use aws_sdk_ec2::types::InstanceAttributeName;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::WorkerBootstrapPayload;
use neargpu_provisioner::{
    aws_client::{AwsEndpointOptions, build_ec2_client},
    aws_ec2::decode_bootstrap_from_user_data_bytes,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// Bridges `aws/aws-emulator` EC2 state (`DescribeInstances`) to local Apple Silicon Metal
/// `neargpu-node-agent` worker processes so the full scale-to-zero cloud lifecycle runs 100% offline.
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let endpoint_url = std::env::var("AWS_ENDPOINT_URL")
        .unwrap_or_else(|_| "https://127.0.0.1:9297".to_string());
    let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
    let node_agent_bin = PathBuf::from(
        std::env::var("NODE_AGENT_BIN")
            .unwrap_or_else(|_| "./target/debug/neargpu-node-agent".to_string()),
    );

    let ec2 = build_ec2_client(&AwsEndpointOptions {
        endpoint_url: Some(endpoint_url.clone()),
        region,
        ca_bundle_path: None,
    })
    .await?;

    let http = reqwest::Client::new();
    let mut active_processes: HashMap<String, Child> = HashMap::new();

    info!(
        aws_endpoint = %endpoint_url,
        node_agent_bin = %node_agent_bin.display(),
        "local EC2 reconciler watching aws-emulator for GPU worker instances"
    );

    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    loop {
        ticker.tick().await;

        let desc = match ec2.describe_instances().send().await {
            Ok(d) => d,
            Err(err) => {
                warn!(error = %err, "ec2:DescribeInstances poll failed (waiting for aws-emulator)");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut desired_running = HashSet::new();

        for reservation in desc.reservations() {
            for inst in reservation.instances() {
                let Some(instance_id) = inst.instance_id() else {
                    continue;
                };
                let state = inst
                    .state()
                    .and_then(|s| s.name())
                    .map(|n| n.as_str())
                    .unwrap_or("unknown");

                let mut is_managed = false;
                let mut join_token = None;
                let mut gw_control_url = None;
                for tag in inst.tags() {
                    match tag.key() {
                        Some("inference:managed") if tag.value() == Some("true") => {
                            is_managed = true;
                        }
                        Some("inference:join-token") => {
                            join_token = tag.value().map(str::to_string);
                        }
                        Some("inference:gateway-control-url") => {
                            gw_control_url = tag.value().map(str::to_string);
                        }
                        _ => {}
                    }
                }

                if !is_managed {
                    continue;
                }

                if matches!(state, "pending" | "running") {
                    desired_running.insert(instance_id.to_string());

                    if !active_processes.contains_key(instance_id) {
                        match resolve_bootstrap(
                            &ec2,
                            &http,
                            instance_id,
                            join_token.as_deref(),
                            gw_control_url.as_deref(),
                        )
                        .await
                        {
                            Ok(bootstrap) => {
                                let bootstrap_json = serde_json::to_string(&bootstrap)?;
                                info!(
                                    instance_id = %instance_id,
                                    model_id = %bootstrap.model_id,
                                    "spawning local Metal node-agent for emulated EC2 instance"
                                );
                                let child = Command::new(&node_agent_bin)
                                    .env("WORKER_BOOTSTRAP_JSON", bootstrap_json)
                                    .env("PROVIDER_INSTANCE_ID", instance_id)
                                    .stdout(Stdio::inherit())
                                    .stderr(Stdio::inherit())
                                    .kill_on_drop(true)
                                    .spawn()
                                    .with_context(|| {
                                        format!("failed spawning {}", node_agent_bin.display())
                                    })?;
                                active_processes.insert(instance_id.to_string(), child);
                            }
                            Err(err) => {
                                warn!(
                                    instance_id = %instance_id,
                                    error = %err,
                                    "garbage-collecting orphaned emulated EC2 instance with expired join token"
                                );
                                let _ = ec2
                                    .terminate_instances()
                                    .instance_ids(instance_id)
                                    .send()
                                    .await;
                            }
                        }
                    }
                }
            }
        }

        // Reap any local worker whose EC2 instance was terminated in `aws-emulator`
        let existing_ids: Vec<String> = active_processes.keys().cloned().collect();
        for inst_id in existing_ids {
            if !desired_running.contains(&inst_id) {
                if let Some(mut child) = active_processes.remove(&inst_id) {
                    info!(
                        instance_id = %inst_id,
                        "EC2 instance terminated in aws-emulator; stopping local Metal node-agent"
                    );
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            } else if let Some(child) = active_processes.get_mut(&inst_id) {
                if let Ok(Some(exit)) = child.try_wait() {
                    warn!(
                        instance_id = %inst_id,
                        ?exit,
                        "local node-agent exited; terminating emulated EC2 instance"
                    );
                    active_processes.remove(&inst_id);
                    let _ = ec2
                        .terminate_instances()
                        .instance_ids(&inst_id)
                        .send()
                        .await;
                }
            }
        }
    }
}

async fn resolve_bootstrap(
    ec2: &aws_sdk_ec2::Client,
    http: &reqwest::Client,
    instance_id: &str,
    join_token: Option<&str>,
    gw_control_url: Option<&str>,
) -> Result<WorkerBootstrapPayload> {
    // 1. Try standard EC2 DescribeInstanceAttribute(userData)
    if let Ok(attr) = ec2
        .describe_instance_attribute()
        .instance_id(instance_id)
        .attribute(InstanceAttributeName::UserData)
        .send()
        .await
    {
        if let Some(b64) = attr.user_data().and_then(|u| u.value()) {
            if let Ok(bytes) = BASE64.decode(b64) {
                if let Ok(payload) = decode_bootstrap_from_user_data_bytes(&bytes) {
                    return Ok(payload);
                }
            }
        }
    }

    // 2. Fallback if `DescribeInstanceAttribute` returns 501 Not Implemented in `aws-emulator`:
    // fetch bootstrap spec directly from Gateway internal bootstrap registry via one-time join token.
    if let (Some(tok), Some(gw)) = (join_token, gw_control_url) {
        let url = format!("{}/internal/bootstrap/{}", gw.trim_end_matches('/'), tok);
        let mut req = http.get(&url);
        if let Ok(cluster_tok) = std::env::var("GATEWAY_CLUSTER_TOKEN") {
            if !cluster_tok.trim().is_empty() {
                req = req.header("x-cluster-token", cluster_tok);
            }
        }
        let payload = req
            .send()
            .await?
            .error_for_status()?
            .json::<WorkerBootstrapPayload>()
            .await?;
        return Ok(payload);
    }

    anyhow::bail!("no UserData or gateway bootstrap tag available for {instance_id}")
}
