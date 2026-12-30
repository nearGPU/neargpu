//! Runs the real reconciler against a stand-in for the EC2 API and a stand-in worker, and checks that
//! no engine outlives the worker that started it.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::{EngineKind, ModelEngineConfig, WorkerBootstrapPayload};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::{Instant, sleep, timeout},
};

const PATIENCE: Duration = Duration::from_secs(20);

/// Like the real worker, it takes its engine down only when it is asked to stop.
const WORKER: &str = r#"#!/bin/sh
sleep 600 &
engine=$!
trap 'kill $engine; exit 0' TERM
echo $engine > "$ENGINE_PID_FILE.tmp" && mv "$ENGINE_PID_FILE.tmp" "$ENGINE_PID_FILE"
wait
"#;

struct Setup {
    reconciler: Child,
    engine: String,
    instance_running: Arc<AtomicBool>,
    dir: PathBuf,
}

/// Starts the reconciler with one running instance and waits until its worker has an engine.
async fn start_with_warm_worker(name: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("ngpu-reconciler-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let worker_bin = dir.join("worker.sh");
    std::fs::write(&worker_bin, WORKER).unwrap();
    std::fs::set_permissions(&worker_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let instance_running = Arc::new(AtomicBool::new(true));
    let endpoint = serve_ec2(Arc::clone(&instance_running)).await;
    let engine_pid_file = dir.join("engine.pid");
    let reconciler = Command::new(env!("CARGO_BIN_EXE_neargpu-local-reconciler"))
        .env("AWS_ENDPOINT_URL", endpoint)
        .env("NODE_AGENT_BIN", &worker_bin)
        .env("ENGINE_PID_FILE", &engine_pid_file)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let engine = read_when_written(&engine_pid_file).await;
    assert!(is_running(&engine).await);
    Setup {
        reconciler,
        engine,
        instance_running,
        dir,
    }
}

/// Answers `DescribeInstances` with one managed instance, and hands out its bootstrap payload.
async fn serve_ec2(instance_running: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let user_data = BASE64.encode(serde_json::to_vec(&bootstrap()).unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let request = read_request(&mut socket).await;
            let state = if instance_running.load(Ordering::SeqCst) {
                "<code>16</code><name>running</name>"
            } else {
                "<code>48</code><name>terminated</name>"
            };
            let body = if request.contains("Action=DescribeInstanceAttribute") {
                format!(
                    "<DescribeInstanceAttributeResponse><instanceId>i-1</instanceId>\
                     <userData><value>{user_data}</value></userData></DescribeInstanceAttributeResponse>"
                )
            } else {
                format!(
                    "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
                     <instanceId>i-1</instanceId><instanceState>{state}</instanceState>\
                     <tagSet><item><key>inference:managed</key><value>true</value></item></tagSet>\
                     </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
                )
            };
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    endpoint
}

async fn read_request(socket: &mut TcpStream) -> String {
    let mut request = String::new();
    let mut chunk = [0u8; 4096];
    // The action is in the form body, which can arrive after the headers.
    while !request.contains("Action=") {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => request.push_str(&String::from_utf8_lossy(&chunk[..n])),
        }
    }
    request
}

fn bootstrap() -> WorkerBootstrapPayload {
    WorkerBootstrapPayload {
        deployment_id: "dep-1".to_string(),
        model_id: "model-1".to_string(),
        s3_uri: "s3://weights/model.gguf".to_string(),
        s3_endpoint_url: None,
        s3_region: "us-east-1".to_string(),
        s3_access_key_id: None,
        s3_secret_access_key: None,
        engine: EngineKind::LlamaServer,
        vram_required_mb: 1024,
        engine_config: ModelEngineConfig {
            context_length: 4096,
            tool_call_grammar: true,
            cache_reuse_tokens: 256,
            speculative_decoding: None,
            extra_args: vec![],
        },
        lora_adapters: vec![],
        gang: None,
        gateway_control_url: "http://127.0.0.1:1".to_string(),
        join_token: "token-1".to_string(),
        worker_id: None,
        idle_timeout_sec: None,
        cluster_token: None,
    }
}

async fn read_when_written(path: &Path) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Ok(content) = tokio::fs::read_to_string(path).await {
            return content.trim().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "{} was never written",
            path.display()
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn is_running(pid: &str) -> bool {
    Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .unwrap()
        .success()
}

/// Fails the test if the engine is still there after a while, and does not leave it behind either.
async fn assert_engine_stops(engine: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_running(engine).await {
        if Instant::now() >= deadline {
            let _ = Command::new("/bin/kill").arg(engine).status().await;
            panic!("the engine outlived its worker");
        }
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_terminated_instance_takes_its_engine_with_it() {
    let mut setup = start_with_warm_worker("terminated").await;

    setup.instance_running.store(false, Ordering::SeqCst);

    assert_engine_stops(&setup.engine).await;
    assert!(
        setup.reconciler.try_wait().unwrap().is_none(),
        "the reconciler has to keep watching for new instances"
    );
    let _ = setup.reconciler.kill().await;
    let _ = std::fs::remove_dir_all(&setup.dir);
}

#[tokio::test]
async fn quitting_the_reconciler_stops_its_workers_first() {
    let mut setup = start_with_warm_worker("quit").await;

    let pid = setup.reconciler.id().unwrap().to_string();
    Command::new("/bin/kill")
        .args(["-s", "TERM", &pid])
        .status()
        .await
        .unwrap();
    let exit = timeout(PATIENCE, setup.reconciler.wait()).await;

    let left_running = is_running(&setup.engine).await;
    assert_engine_stops(&setup.engine).await;
    assert!(
        !left_running,
        "the reconciler quit before its worker had stopped"
    );
    assert!(exit.unwrap().unwrap().success());
    let _ = std::fs::remove_dir_all(&setup.dir);
}
