//! Runs the real worker with an engine that never finishes loading, and checks that the engine goes
//! away when the worker stops, or when the Gateway gives up on it.

use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    EngineKind, GatewayToNodeFrame, ModelEngineConfig, NodeToGatewayFrame, WorkerBootstrapPayload,
};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const PATIENCE: Duration = Duration::from_secs(20);

/// Never answers a health check, like `llama-server` while it reads a large model.
const LOADING_ENGINE: &str = r#"#!/bin/sh
echo $$ > "$ENGINE_PID_FILE.tmp" && mv "$ENGINE_PID_FILE.tmp" "$ENGINE_PID_FILE"
exec sleep 600
"#;

/// A storage with one small model. It counts how often the weights are requested, and holds them
/// back until it is told to send them.
struct Storage {
    endpoint: String,
    requested: watch::Receiver<u32>,
    send_weights: watch::Sender<bool>,
}

impl Storage {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (count, requested) = watch::channel(0);
        let (send_weights, may_send) = watch::channel(false);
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
                let (manifest, count, mut may_send) =
                    (manifest.clone(), count.clone(), may_send.clone());
                tokio::spawn(async move {
                    let mut request = [0u8; 8192];
                    let length = socket.read(&mut request).await.unwrap_or(0);
                    let body = if String::from_utf8_lossy(&request[..length]).contains("manifest") {
                        manifest
                    } else {
                        count.send_modify(|n| *n += 1);
                        let _ = may_send.wait_for(|&may| may).await;
                        "GGUF".to_string()
                    };
                    let length = body.len();
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                 Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        Self {
            endpoint,
            requested,
            send_weights,
        }
    }

    fn bootstrap(&self) -> WorkerBootstrapPayload {
        WorkerBootstrapPayload {
            deployment_id: "dep-1".to_string(),
            model_id: "model-1".to_string(),
            s3_uri: "s3://weights/model.gguf".to_string(),
            s3_endpoint_url: Some(self.endpoint.clone()),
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
}

/// A folder for one worker, with its cache and the engine that it starts.
struct Workplace {
    dir: PathBuf,
}

impl Workplace {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ngpu-stop-while-loading-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cache/weights")).unwrap();
        let engine_bin = dir.join("engine.sh");
        std::fs::write(&engine_bin, LOADING_ENGINE).unwrap();
        std::fs::set_permissions(&engine_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn with_cached_weights(name: &str) -> Self {
        let workplace = Self::new(name);
        std::fs::write(workplace.cached_weights(), b"GGUF").unwrap();
        workplace
    }

    fn cached_weights(&self) -> PathBuf {
        self.dir.join("cache/weights/model.gguf")
    }

    fn run(&self, worker: &mut Command) -> Child {
        worker
            .env("WORKER_CACHE_DIR", self.dir.join("cache"))
            .env("LLAMA_SERVER_BIN", self.dir.join("engine.sh"))
            .env("ENGINE_PID_FILE", self.dir.join("engine.pid"))
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn run_standby(&self, gateway: &TcpListener) -> Child {
        let gateway_url = format!("http://{}", gateway.local_addr().unwrap());
        self.run(
            Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent")).args([
                "standby",
                "--node-id",
                "node-1",
                "--gateway-url",
                &gateway_url,
            ]),
        )
    }

    /// Waits until the worker has started an engine that this function has not returned yet.
    async fn next_engine(&self) -> String {
        let pid_file = self.dir.join("engine.pid");
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                std::fs::remove_file(&pid_file).unwrap();
                let pid = pid.trim().to_string();
                assert!(is_running(&pid).await);
                return pid;
            }
            assert!(Instant::now() < deadline, "no engine was started");
            sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Workplace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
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

async fn expect_gone(engine: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_running(engine).await {
        if Instant::now() >= deadline {
            let _ = Command::new("/bin/kill").arg(engine).status().await;
            panic!("the engine is still running");
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// The Gateway's end of the connection to a standby worker.
struct StandbyNode(WebSocketStream<TcpStream>);

impl StandbyNode {
    async fn accept(gateway: &TcpListener) -> Self {
        let (socket, _) = gateway.accept().await.unwrap();
        let mut node = Self(accept_async(socket).await.unwrap());
        let hello = node.answer().await;
        assert!(matches!(hello, NodeToGatewayFrame::StandbyHello { .. }));
        node
    }

    async fn send(&mut self, frame: GatewayToNodeFrame) {
        let text = serde_json::to_string(&frame).unwrap();
        self.0.send(Message::Text(text.into())).await.unwrap();
    }

    async fn spawn_engine(&mut self, request: &str, storage: &Storage) {
        self.send(GatewayToNodeFrame::SpawnEngine {
            request_id: request.to_string(),
            worker_id: "worker-1".to_string(),
            bootstrap: Box::new(storage.bootstrap()),
        })
        .await;
    }

    async fn stop_engine(&mut self, request: &str) {
        self.send(GatewayToNodeFrame::StopEngine {
            request_id: request.to_string(),
            worker_id: "worker-1".to_string(),
        })
        .await;
    }

    async fn answer(&mut self) -> NodeToGatewayFrame {
        loop {
            let message = timeout(PATIENCE, self.0.next())
                .await
                .expect("the worker did not answer");
            if let Message::Text(text) = message.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn expect_given_up(&mut self, request: &str) {
        match self.answer().await {
            NodeToGatewayFrame::EngineError { request_id, .. } => assert_eq!(request_id, request),
            other => panic!("expected an error for {request}, got {other:?}"),
        }
    }

    async fn expect_stopped(&mut self, request: &str) {
        match self.answer().await {
            NodeToGatewayFrame::EngineStopped { request_id, .. } => assert_eq!(request_id, request),
            other => panic!("expected {request} to stop the engine, got {other:?}"),
        }
    }
}

/// Asks the worker to stop, and expects both the worker and its engine to go away.
async fn assert_stops_with_its_engine(mut worker: Child, engine: &str) {
    let pid = worker.id().unwrap().to_string();
    Command::new("/bin/kill")
        .args(["-s", "TERM", &pid])
        .status()
        .await
        .unwrap();
    let exit = timeout(Duration::from_secs(5), worker.wait()).await;
    expect_gone(engine).await;
    let exit = exit
        .expect("the worker did not react to the request")
        .unwrap();
    assert!(exit.success(), "worker ended with {exit}");
}

#[tokio::test]
async fn a_cloud_worker_stops_while_its_engine_loads() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_cached_weights("cloud");
    let worker = workplace.run(Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent")).env(
        "WORKER_BOOTSTRAP_JSON",
        serde_json::to_string(&storage.bootstrap()).unwrap(),
    ));
    let engine = workplace.next_engine().await;
    assert_stops_with_its_engine(worker, &engine).await;
}

#[tokio::test]
async fn a_standby_worker_stops_while_its_engine_loads() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_cached_weights("standby");
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker = workplace.run_standby(&gateway);
    let mut node = StandbyNode::accept(&gateway).await;
    node.spawn_engine("start", &storage).await;
    let engine = workplace.next_engine().await;
    assert_stops_with_its_engine(worker, &engine).await;
}

#[tokio::test]
async fn a_standby_worker_gives_up_a_start_when_the_gateway_does() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_cached_weights("gives-up");
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _worker = workplace.run_standby(&gateway);
    let mut node = StandbyNode::accept(&gateway).await;

    // The Gateway stops the engine that it is waiting for
    node.spawn_engine("first", &storage).await;
    let first = workplace.next_engine().await;
    node.stop_engine("stop").await;
    node.expect_given_up("first").await;
    node.expect_stopped("stop").await;
    expect_gone(&first).await;

    // It asks for another one
    node.spawn_engine("second", &storage).await;
    let second = workplace.next_engine().await;
    node.spawn_engine("third", &storage).await;
    node.expect_given_up("second").await;
    let third = workplace.next_engine().await;
    expect_gone(&second).await;

    // It goes away
    drop(node);
    expect_gone(&third).await;
}

#[tokio::test]
async fn a_download_goes_on_when_its_start_is_given_up() {
    let mut storage = Storage::start().await;
    let workplace = Workplace::new("download");
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _worker = workplace.run_standby(&gateway);
    let mut node = StandbyNode::accept(&gateway).await;

    node.spawn_engine("first", &storage).await;
    timeout(PATIENCE, storage.requested.wait_for(|&n| n == 1))
        .await
        .expect("the weights were not requested")
        .unwrap();
    node.stop_engine("stop").await;
    node.expect_given_up("first").await;
    node.expect_stopped("stop").await;

    // The next start waits for the same download, and does not begin another one
    node.spawn_engine("second", &storage).await;
    sleep(Duration::from_millis(500)).await;
    assert!(!workplace.cached_weights().exists());
    storage.send_weights.send(true).unwrap();
    let engine = workplace.next_engine().await;
    assert_eq!(std::fs::read(workplace.cached_weights()).unwrap(), b"GGUF");
    assert_eq!(*storage.requested.borrow(), 1);

    drop(node);
    expect_gone(&engine).await;
}
