use anyhow::{Context, Result, anyhow};
use aws_sdk_ec2::types::InstanceAttributeName;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::WorkerBootstrapPayload;
use neargpu_provisioner::{
    aws_client::{AwsEndpointOptions, build_ec2_client},
    aws_ec2::decode_bootstrap_from_user_data_bytes,
    http_client,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    task::JoinSet,
};
use tracing::{info, warn};

/// What a worker may need on top of `ENGINE_STOP_GRACE_SEC`: it can ask the engine to release its
/// memory first, and gives up on that after three seconds.
const WORKER_STOP_MARGIN: Duration = Duration::from_secs(5);

/// Bridges `aws/aws-emulator` EC2 state (`DescribeInstances`) to local Apple Silicon Metal
/// `neargpu-node-agent` worker processes so the full scale-to-zero cloud lifecycle runs 100% offline.
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let endpoint_url =
        std::env::var("AWS_ENDPOINT_URL").unwrap_or_else(|_| "https://127.0.0.1:9297".to_string());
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

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut active_processes: HashMap<String, Child> = HashMap::new();
    let mut stopping: JoinSet<()> = JoinSet::new();

    info!(
        aws_endpoint = %endpoint_url,
        node_agent_bin = %node_agent_bin.display(),
        "local EC2 reconciler watching aws-emulator for GPU worker instances"
    );

    let result = tokio::select! {
        result = reconcile(&ec2, &node_agent_bin, &mut active_processes, &mut stopping) => result,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
    };

    // Whatever ended the loop, the workers that are left still have engines to unload.
    info!(
        workers = active_processes.len(),
        "stopping local workers before exiting"
    );
    for worker in active_processes.into_values() {
        stopping.spawn(stop_worker(worker, resolve_worker_stop_grace()));
    }
    while stopping.join_next().await.is_some() {}
    result
}

/// Keeps local workers in line with the emulated instances until something fails. `main` may drop it
/// at any `await`, so a worker always has to be in `active_processes` or in `stopping` by then.
async fn reconcile(
    ec2: &aws_sdk_ec2::Client,
    node_agent_bin: &Path,
    active_processes: &mut HashMap<String, Child>,
    stopping: &mut JoinSet<()>,
) -> Result<()> {
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    loop {
        ticker.tick().await;
        while stopping.try_join_next().is_some() {}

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
                            ec2,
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
                                let child = Command::new(node_agent_bin)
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
                                    error = %format!("{err:#}"),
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
                if let Some(child) = active_processes.remove(&inst_id) {
                    info!(
                        instance_id = %inst_id,
                        "EC2 instance terminated in aws-emulator; stopping local Metal node-agent"
                    );
                    stopping.spawn(stop_worker(child, resolve_worker_stop_grace()));
                }
            } else if let Some(child) = active_processes.get_mut(&inst_id)
                && let Ok(Some(exit)) = child.try_wait()
            {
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

fn resolve_worker_stop_grace() -> Duration {
    let engine_grace_sec = std::env::var("ENGINE_STOP_GRACE_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(12);
    Duration::from_secs(engine_grace_sec) + WORKER_STOP_MARGIN
}

/// Asks a worker to stop and waits while it unloads its engine. Only the worker knows its engine, so
/// a worker that is killed right away leaves `llama-server` running with the model in memory.
async fn stop_worker(mut worker: Child, grace: Duration) {
    let Some(pid) = worker.id() else {
        return;
    };
    let _ = Command::new("/bin/kill")
        .args(["-s", "TERM", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .await;
    if tokio::time::timeout(grace, worker.wait()).await.is_ok() {
        return;
    }

    warn!(
        pid,
        grace_sec = grace.as_secs(),
        "local node-agent did not stop in time; killing it and its engine"
    );
    // The engine goes first. Once the worker is gone, nothing connects the two any more.
    let _ = Command::new("pkill")
        .args(["-KILL", "-P", &pid.to_string()])
        .status()
        .await;
    let _ = worker.kill().await;
}

async fn resolve_bootstrap(
    ec2: &aws_sdk_ec2::Client,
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
        && let Some(b64) = attr.user_data().and_then(|u| u.value())
        && let Ok(bytes) = BASE64.decode(b64)
        && let Ok(payload) = decode_bootstrap_from_user_data_bytes(&bytes)
    {
        return Ok(payload);
    }

    // 2. Fallback if `DescribeInstanceAttribute` returns 501 Not Implemented in `aws-emulator`:
    // fetch bootstrap spec directly from Gateway internal bootstrap registry via one-time join token.
    if let (Some(tok), Some(gw)) = (join_token, gw_control_url) {
        let cluster_token = std::env::var("GATEWAY_CLUSTER_TOKEN").unwrap_or_default();
        return fetch_bootstrap(gw, tok, &cluster_token).await;
    }

    anyhow::bail!("no UserData or gateway bootstrap tag available for {instance_id}")
}

/// Asks the Gateway what the worker with this join token has to do.
async fn fetch_bootstrap(
    gateway: &str,
    join_token: &str,
    cluster_token: &str,
) -> Result<WorkerBootstrapPayload> {
    let http = http_client().build()?;
    let gateway = gateway.trim_end_matches('/');
    let mut request = http.get(format!("{gateway}/internal/bootstrap/{join_token}"));
    if !cluster_token.trim().is_empty() {
        request = request.header("x-cluster-token", cluster_token);
    }
    let answer = async { request.send().await?.error_for_status()?.bytes().await };
    // Without the whole address, because the join token is part of it
    let answer = answer.await.map_err(reqwest::Error::without_url);
    let answer = answer.with_context(|| format!("no bootstrap from the Gateway at {gateway}"))?;
    // The error itself could quote the credentials for the bucket
    serde_json::from_slice(&answer)
        .map_err(|_| anyhow!("the bootstrap from the Gateway at {gateway} makes no sense"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn the_tokens_of_a_worker_go_to_no_other_server() {
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let other = format!("http://{}", elsewhere.local_addr().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", listener.local_addr().unwrap());
        let answer = format!(
            "HTTP/1.1 307 Moved\r\nLocation: {other}/new?token=hidden\r\nContent-Length: 0\r\n\r\n"
        );
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let _ = client.read(&mut [0; 4096]).await;
            let _ = client.write_all(answer.as_bytes()).await;
        });

        let fetching = fetch_bootstrap(&gateway, "join-token", "cluster-token");
        let fetched = tokio::time::timeout(Duration::from_secs(20), fetching).await;
        let error = format!("{:#}", fetched.expect("it still waits").unwrap_err());
        assert!(error.contains(&gateway), "{error}");
        assert!(error.contains(&other), "{error}");
        assert!(!error.contains("join-token"), "{error}");
        assert!(!error.contains("hidden"), "{error}");
        let connection = elsewhere.accept().map_err(|err| err.kind());
        assert_eq!(connection.unwrap_err(), std::io::ErrorKind::WouldBlock);
    }

    async fn is_running(pid: &str) -> bool {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap()
            .success()
    }

    #[tokio::test]
    async fn a_worker_that_does_not_stop_is_killed_together_with_its_engine() {
        let pid_file =
            std::env::temp_dir().join(format!("ngpu-stuck-worker-{}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        // `sleep` stands in for the engine. Both ignore SIGTERM.
        let worker = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"trap '' TERM; sleep 600 & echo $! > "$0.tmp"; mv "$0.tmp" "$0"; wait"#)
            .arg(&pid_file)
            .spawn()
            .unwrap();
        let worker_pid = worker.id().unwrap().to_string();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !pid_file.exists() {
            assert!(tokio::time::Instant::now() < deadline, "no engine started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let engine_pid = std::fs::read_to_string(&pid_file).unwrap();
        let engine_pid = engine_pid.trim();
        assert!(is_running(engine_pid).await);

        stop_worker(worker, Duration::from_millis(200)).await;

        // The engine has no parent left, so the system may take a moment to remove it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while is_running(engine_pid).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the engine outlived its worker"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!is_running(&worker_pid).await);
        let _ = std::fs::remove_file(&pid_file);
    }
}
