//! Runs the real worker with an engine that never finishes loading, and checks that stopping the
//! worker stops the engine too.

use neargpu_protocol::{EngineKind, ModelEngineConfig, WorkerBootstrapPayload};
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
    time::{Instant, sleep, timeout},
};

const PATIENCE: Duration = Duration::from_secs(20);

/// Never answers a health check, like `llama-server` while it reads a large model.
const LOADING_ENGINE: &str = r#"#!/bin/sh
echo $$ > "$ENGINE_PID_FILE.tmp" && mv "$ENGINE_PID_FILE.tmp" "$ENGINE_PID_FILE"
exec sleep 600
"#;

/// Answers every request with the manifest of a model that is already in the worker's cache.
async fn serve_manifest() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let manifest = serde_json::json!({
        "fileName": "model.gguf",
        "totalBytes": 4,
        "shardSizeBytes": 4,
        "shardCount": 1,
        "s3ShardCount": 1,
        "overflowDir": null,
    })
    .to_string();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{manifest}",
                        manifest.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    endpoint
}

fn bootstrap(s3_endpoint_url: String) -> WorkerBootstrapPayload {
    WorkerBootstrapPayload {
        deployment_id: "dep-1".to_string(),
        model_id: "model-1".to_string(),
        s3_uri: "s3://weights/model.gguf".to_string(),
        s3_endpoint_url: Some(s3_endpoint_url),
        s3_region: "us-east-1".to_string(),
        s3_access_key_id: Some("test".to_string()),
        s3_secret_access_key: Some("test".to_string()),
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

/// Starts the worker, asks it to stop as soon as its engine is loading, and expects both to go away.
async fn assert_stops_while_loading(name: &str, mut worker: Command) {
    let dir = std::env::temp_dir().join(format!(
        "ngpu-stop-while-loading-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("cache/weights")).unwrap();
    std::fs::write(dir.join("cache/weights/model.gguf"), b"GGUF").unwrap();
    let engine_bin = dir.join("engine.sh");
    std::fs::write(&engine_bin, LOADING_ENGINE).unwrap();
    std::fs::set_permissions(&engine_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let engine_pid_file = dir.join("engine.pid");

    let mut worker = worker
        .env("WORKER_CACHE_DIR", dir.join("cache"))
        .env("LLAMA_SERVER_BIN", &engine_bin)
        .env("ENGINE_PID_FILE", &engine_pid_file)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let engine = read_when_written(&engine_pid_file).await;
    assert!(is_running(&engine).await);

    let pid = worker.id().unwrap().to_string();
    Command::new("/bin/kill")
        .args(["-s", "TERM", &pid])
        .status()
        .await
        .unwrap();
    let exit = timeout(Duration::from_secs(5), worker.wait()).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    while is_running(&engine).await {
        if Instant::now() >= deadline {
            let _ = Command::new("/bin/kill").arg(&engine).status().await;
            panic!("the engine is still running, worker: {exit:?}");
        }
        sleep(Duration::from_millis(20)).await;
    }
    let exit = exit
        .expect("the worker did not react to the request")
        .unwrap();
    assert!(exit.success(), "worker ended with {exit}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_cloud_worker_stops_while_its_engine_loads() {
    let mut worker = Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent"));
    worker.env(
        "WORKER_BOOTSTRAP_JSON",
        serde_json::to_string(&bootstrap(serve_manifest().await)).unwrap(),
    );
    assert_stops_while_loading("cloud", worker).await;
}
