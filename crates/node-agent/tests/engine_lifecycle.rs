//! Runs the real worker with small scripts as its engine. Checks that an engine that is still loading
//! goes away when the worker stops or the Gateway gives up on it, that the worker reports an engine
//! that ends by itself, that a cloud worker says why it could not start, and that it lives exactly as
//! long as somebody needs it.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    EngineKind, GatewayToNodeFrame, ModelEngineConfig, NodeToGatewayFrame, WorkerBootstrapPayload,
};
use rustls::{ServerConfig, crypto::ring};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::Value;
use std::{
    future::poll_fn,
    net::{SocketAddr, ToSocketAddrs},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{
    WebSocketStream, accept_async,
    tungstenite::{
        Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

const PATIENCE: Duration = Duration::from_secs(20);

/// What the worker says about an engine that was killed.
const KILLED: &str = "the engine stopped (signal: 9 (SIGKILL))";

/// How Amazon S3 says that a key may not read a file, and what the worker makes of it.
const DENIED: &str = "<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>";
const DENIED_DOWNLOAD: &str = "S3 GetObject failed for s3://weights/model.gguf.manifest.json: \
                               403 Forbidden, AccessDenied: Access Denied";

/// The requests on which `READY_ENGINE` crashes.
const CRASHES: [&str; 3] = [
    "crash before the reply",
    "crash in a reply",
    "crash in a reply in chunks",
];

/// Never answers a health check, like `llama-server` while it reads a large model.
const LOADING_ENGINE: &str = r#"#!/bin/sh
echo $$ > "$ENGINE_PID_FILE.tmp" && mv "$ENGINE_PID_FILE.tmp" "$ENGINE_PID_FILE"
exec sleep 600
"#;

/// Ends like `llama-server` when it cannot load its model, and writes a last line without an end.
const FAILING_ENGINE: &str = r#"#!/bin/sh
echo "0.00.100.000 I srv    load_model: loading model '/a/path'" >&2
echo "0.00.200.000 E llama_model_load: the file is cut off" >&2
echo "0.00.300.000 I srv    operator(): cleaning up before exit..." >&2
printf "0.00.400.000 E srv  server_run_i: exiting" >&2
exit 3
"#;

/// Ready at once. It answers over HTTP/1.0 like `mlx-lm`, where a crash looks like the end of a reply, or
/// in chunks like `llama-server`, and crashes when it is asked to. It ends by itself after a minute,
/// because a test that fails can leave it behind.
const READY_ENGINE: &str = r#"#!/bin/sh
echo $$ > "$ENGINE_PID_FILE.tmp" && mv "$ENGINE_PID_FILE.tmp" "$ENGINE_PID_FILE"
while [ "$1" != --port ]; do shift; done
exec python3 -c '
import http.server, os, signal, socket, socketserver, sys, time

class Engine(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        request = self.rfile.read(int(self.headers["Content-Length"]))
        if request == b"crash before the reply":
            os.kill(os.getpid(), signal.SIGKILL)
        if request == b"exit before the reply":
            end_with("error in the request: hello", 3)
        in_chunks = request == b"crash in a reply in chunks"
        if in_chunks:
            self.protocol_version = "HTTP/1.1"
        self.send_response(200)
        if in_chunks:
            self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        self.wfile.write(b"9\r\nsome text\r\n" if in_chunks else b"some text")
        if request.startswith(b"crash"):
            # A process that dies closes its connections first, and then stops accepting new ones
            self.connection.shutdown(socket.SHUT_RDWR)
            time.sleep(0.05)
            os.kill(os.getpid(), signal.SIGKILL)

def end_with(last_words, status):
    sys.stderr.write("one more line\n" * 1000 + last_words + "\n")
    os._exit(status)

signal.signal(signal.SIGTERM, lambda *_: end_with("the engine cleans up", 0))
signal.alarm(60)
# Not an HTTPServer: it looks up its own name first, and a Mac of GitHub takes half a minute for that
socketserver.TCPServer(("127.0.0.1", int(sys.argv[1])), Engine).serve_forever()
' "$2"
"#;

/// Held while a test opens a socket or starts a worker. macOS opens a socket first and hides it from
/// other programs after that. A worker that another test starts in between inherits it, and it stays
/// open when the test closes it. Nobody then notices that a Gateway has gone away.
static SOCKET_OR_WORKER: Mutex<()> = Mutex::new(());

fn listen(address: impl ToSocketAddrs) -> TcpListener {
    let _alone = SOCKET_OR_WORKER.lock().unwrap();
    let listener = std::net::TcpListener::bind(address).unwrap();
    listener.set_nonblocking(true).unwrap();
    TcpListener::from_std(listener).unwrap()
}

async fn accept(listener: &TcpListener) -> TcpStream {
    let accepted = poll_fn(|context| {
        let _alone = SOCKET_OR_WORKER.lock().unwrap();
        listener.poll_accept(context)
    });
    accepted.await.unwrap().0
}

/// A storage with one small model. It counts how often the weights are requested, and holds them
/// back until it is told to send them.
struct Storage {
    endpoint: String,
    requested: watch::Receiver<u32>,
    send_weights: watch::Sender<bool>,
}

impl Storage {
    /// Refuses every request with this explanation.
    async fn refusing(explanation: String) -> Self {
        let listener = listen("127.0.0.1:0");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0u8; 8192]).await;
                let length = explanation.len();
                let head = format!("HTTP/1.1 403 Forbidden\r\nContent-Length: {length}");
                let answer = format!("{head}\r\nConnection: close\r\n\r\n{explanation}");
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        Self {
            endpoint,
            requested: watch::channel(0).1,
            send_weights: watch::channel(false).0,
        }
    }

    async fn start() -> Self {
        let listener = listen("127.0.0.1:0");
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
            worker_id: None,
            idle_timeout_sec: None,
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
            "ngpu-engine-lifecycle-{name}-{}",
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

    fn with_ready_engine(name: &str) -> Self {
        let workplace = Self::with_cached_weights(name);
        std::fs::write(workplace.dir.join("engine.sh"), READY_ENGINE).unwrap();
        workplace
    }

    fn cached_weights(&self) -> PathBuf {
        self.dir.join("cache/weights/model.gguf")
    }

    /// Lets a worker write its log into a file of this folder.
    fn logged<'a>(&self, worker: &'a mut Command) -> &'a mut Command {
        worker.stderr(std::fs::File::create(self.dir.join("worker.log")).unwrap())
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("worker.log")).unwrap()
    }

    fn run(&self, worker: &mut Command) -> Child {
        let _alone = SOCKET_OR_WORKER.lock().unwrap();
        worker
            .env("WORKER_CACHE_DIR", self.dir.join("cache"))
            .env("LLAMA_SERVER_BIN", self.dir.join("engine.sh"))
            .env("ENGINE_PID_FILE", self.dir.join("engine.pid"))
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn run_standby(&self, gateway: &TcpListener) -> Child {
        self.run(&mut standby_worker(gateway))
    }

    /// Runs a worker as on a rented machine that nobody can connect to.
    fn run_in_the_cloud(&self, gateway: SocketAddr, storage: &Storage, idle_sec: u64) -> Child {
        self.run(&mut cloud_worker(
            &format!("http://{gateway}"),
            storage,
            idle_sec,
        ))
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

fn standby_worker(gateway: &TcpListener) -> Command {
    let gateway_url = format!("http://{}", gateway.local_addr().unwrap());
    let mut worker = Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent"));
    worker.args(["standby", "--node-id", "node-1", "--gateway-url"]);
    worker.arg(gateway_url);
    worker
}

/// The command that starts a worker on a rented machine that nobody can connect to.
fn cloud_worker(gateway_url: &str, storage: &Storage, idle_sec: u64) -> Command {
    let bootstrap = WorkerBootstrapPayload {
        gateway_control_url: gateway_url.to_string(),
        worker_id: Some("worker-1".to_string()),
        idle_timeout_sec: Some(idle_sec),
        cluster_token: Some("cluster-token".to_string()),
        ..storage.bootstrap()
    };
    let bootstrap = serde_json::to_string(&bootstrap).unwrap();
    let mut worker = Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent"));
    worker
        .env("WORKER_USE_TUNNEL", "1")
        .env("WORKER_BOOTSTRAP_JSON", bootstrap);
    worker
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

/// The Gateway's end of the connection to a worker.
struct Tunnel(WebSocketStream<TcpStream>);

impl Tunnel {
    /// Waits for a worker to connect, and returns the first thing that it says.
    async fn accept(gateway: &TcpListener) -> (Self, NodeToGatewayFrame) {
        let socket = timeout(PATIENCE, accept(gateway)).await;
        let socket = socket.expect("no worker has connected");
        let mut tunnel = Self(accept_async(socket).await.unwrap());
        let hello = tunnel.answer().await;
        (tunnel, hello)
    }

    async fn of_standby_node(gateway: &TcpListener) -> Self {
        let (tunnel, hello) = Self::accept(gateway).await;
        assert!(matches!(hello, NodeToGatewayFrame::StandbyHello { .. }));
        tunnel
    }

    /// Takes in a cloud worker that identifies itself with the token of its machine.
    async fn of_cloud_worker(gateway: &TcpListener) -> Self {
        let (mut tunnel, hello) = Self::accept(gateway).await;
        match hello {
            NodeToGatewayFrame::EphemeralHello { registration } => {
                assert_eq!(registration.join_token, "token-1");
            }
            other => panic!("expected a cloud worker, got {other:?}"),
        }
        tunnel.0.send(Message::Ping("".into())).await.unwrap();
        tunnel
    }

    async fn close(&mut self, code: CloseCode) {
        let reason = "".into();
        self.0
            .close(Some(CloseFrame { code, reason }))
            .await
            .unwrap();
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

    async fn request(&mut self, body: &str) {
        self.send(GatewayToNodeFrame::HttpRequest {
            stream_id: "reply".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![],
            body_b64: BASE64.encode(body),
        })
        .await;
    }

    async fn expect_some_text(&mut self) {
        let head = self.answer().await;
        assert!(matches!(head, NodeToGatewayFrame::HttpResponseHead { .. }));
        match self.answer().await {
            NodeToGatewayFrame::HttpResponseChunk { chunk_b64, .. } => {
                assert_eq!(chunk_b64, BASE64.encode("some text"));
            }
            other => panic!("expected some text, got {other:?}"),
        }
    }

    async fn answer(&mut self) -> NodeToGatewayFrame {
        let text = async {
            loop {
                if let Message::Text(text) = self.0.next().await.unwrap().unwrap() {
                    break text;
                }
            }
        };
        let text = timeout(PATIENCE, text)
            .await
            .expect("the worker did not answer");
        serde_json::from_str(&text).unwrap()
    }

    async fn expect_report(&mut self, reason: &str) {
        match self.answer().await {
            NodeToGatewayFrame::EngineExited { worker_id, message } => {
                assert_eq!(worker_id, "worker-1");
                assert_eq!(message, reason);
            }
            other => panic!("expected a report about the engine, got {other:?}"),
        }
    }

    async fn expect_ready(&mut self, request: &str) {
        match self.answer().await {
            NodeToGatewayFrame::EngineReady { request_id, .. } => assert_eq!(request_id, request),
            other => panic!("expected {request} to start an engine, got {other:?}"),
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

/// Receives what a worker says about a start that has failed, and returns the reason.
async fn failed_start(worker: &mut (impl AsyncRead + Unpin)) -> String {
    let report = async {
        let mut request = Vec::new();
        loop {
            let read = worker.read_buf(&mut request).await.unwrap();
            assert_ne!(read, 0, "{}", String::from_utf8_lossy(&request));
            let mut parts = request.splitn(2, |byte| *byte == b'{');
            let head = String::from_utf8_lossy(parts.next().unwrap()).to_lowercase();
            let body = [b"{", parts.next().unwrap_or_default()].concat();
            if let Ok(body) = serde_json::from_slice::<Value>(&body) {
                break (head, body);
            }
        }
    };
    let (head, body) = timeout(PATIENCE, report).await.expect("no whole report");
    assert!(head.starts_with("post /internal/nodes/start-failed http/1.1\r\n"));
    assert!(head.contains("\r\nx-cluster-token: cluster-token\r\n"));
    assert_eq!(body["joinToken"], "token-1");
    body["reason"].as_str().unwrap().to_string()
}

/// Waits for a worker that tells the Gateway why its start has failed.
async fn next_failed_start(gateway: &TcpListener) -> (TcpStream, String) {
    let worker = timeout(PATIENCE, accept(gateway)).await;
    let mut worker = worker.expect("no worker has connected");
    let reason = failed_start(&mut worker).await;
    (worker, reason)
}

fn answer(status: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Expects a worker to end because its start has failed. A provider that restarts workers goes by the
/// status.
async fn assert_fails_within(seconds: u64, mut worker: Child) {
    let exit = timeout(Duration::from_secs(seconds), worker.wait()).await;
    let exit = exit.expect("the worker is still running").unwrap();
    assert_eq!(exit.code(), Some(1), "worker ended with {exit}");
}

/// Expects a worker to end by itself without an error, together with its engine.
async fn assert_ends_with_its_engine(mut worker: Child, engine: &str) {
    let exit = timeout(Duration::from_secs(5), worker.wait()).await;
    expect_gone(engine).await;
    let exit = exit.expect("the worker is still running").unwrap();
    assert!(exit.success(), "worker ended with {exit}");
}

/// Asks the worker to stop, and expects both the worker and its engine to go away.
async fn assert_stops_with_its_engine(worker: Child, engine: &str) {
    let pid = worker.id().unwrap().to_string();
    Command::new("/bin/kill")
        .args(["-s", "TERM", &pid])
        .status()
        .await
        .unwrap();
    assert_ends_with_its_engine(worker, engine).await;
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
    let gateway = listen("127.0.0.1:0");
    let worker = workplace.run_standby(&gateway);
    let mut node = Tunnel::of_standby_node(&gateway).await;
    node.spawn_engine("start", &storage).await;
    let engine = workplace.next_engine().await;
    assert_stops_with_its_engine(worker, &engine).await;
}

#[tokio::test]
async fn a_standby_worker_gives_up_a_start_when_the_gateway_does() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_cached_weights("gives-up");
    let gateway = listen("127.0.0.1:0");
    let _worker = workplace.run_standby(&gateway);
    let mut node = Tunnel::of_standby_node(&gateway).await;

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

/// The Gateway passes the errors of a standby node on to its clients.
#[tokio::test]
async fn a_standby_worker_repeats_neither_a_key_nor_a_page_from_the_storage() {
    let unknown_key = "<Error><Code>InvalidAccessKeyId</Code><Message>No such key.</Message>\
                       <AWSAccessKeyId>storage-key-id</AWSAccessKeyId></Error>";
    let page = format!("<html>{}</html>", "Who are you? ".repeat(1500));
    let workplace = Workplace::new("storage-refuses");
    let gateway = listen("127.0.0.1:0");
    let _worker = workplace.run_standby(&gateway);
    let mut node = Tunnel::of_standby_node(&gateway).await;
    for (explanation, expected) in [
        (
            unknown_key.to_string(),
            "403 Forbidden, InvalidAccessKeyId: No such key.",
        ),
        (page, "403 Forbidden"),
    ] {
        let storage = Storage::refusing(explanation).await;
        node.send(GatewayToNodeFrame::SpawnEngine {
            request_id: "start".to_string(),
            worker_id: "worker-1".to_string(),
            bootstrap: Box::new(WorkerBootstrapPayload {
                s3_access_key_id: Some("storage-key-id".to_string()),
                s3_secret_access_key: Some("storage-secret".to_string()),
                ..storage.bootstrap()
            }),
        })
        .await;
        match node.answer().await {
            NodeToGatewayFrame::EngineError { message, .. } => assert_eq!(
                message,
                format!(
                    "S3 GetObject failed for s3://weights/model.gguf.manifest.json: {expected}"
                )
            ),
            other => panic!("expected an error, got {other:?}"),
        }
    }
    // Only a rented worker makes a call of its own about that
    let call = timeout(Duration::from_millis(300), accept(&gateway)).await;
    assert!(call.is_err());
}

#[tokio::test]
async fn a_download_goes_on_when_its_start_is_given_up() {
    let mut storage = Storage::start().await;
    let workplace = Workplace::new("download");
    let gateway = listen("127.0.0.1:0");
    let _worker = workplace.run_standby(&gateway);
    let mut node = Tunnel::of_standby_node(&gateway).await;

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

#[tokio::test]
async fn a_standby_worker_reports_an_engine_that_crashes_and_starts_another() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_ready_engine("crash");
    let gateway = listen("127.0.0.1:0");
    let _worker = workplace.run_standby(&gateway);
    let mut node = Tunnel::of_standby_node(&gateway).await;

    // The reason comes instead of the end of the reply, which would look like a normal one
    for request in CRASHES {
        node.spawn_engine(request, &storage).await;
        node.expect_ready(request).await;
        node.request(request).await;
        if request != "crash before the reply" {
            node.expect_some_text().await;
        }
        node.expect_report(KILLED).await;
    }

    // An engine that works and is asked to stop is not reported
    let _ = std::fs::remove_file(workplace.dir.join("engine.pid"));
    node.spawn_engine("start", &storage).await;
    let engine = workplace.next_engine().await;
    node.expect_ready("start").await;
    node.request("hello").await;
    node.expect_some_text().await;
    let end = timeout(Duration::from_secs(2), node.answer()).await;
    assert!(
        matches!(
            end,
            Ok(NodeToGatewayFrame::HttpResponseEnd { error: None, .. })
        ),
        "{end:?}"
    );
    node.stop_engine("stop").await;
    node.expect_stopped("stop").await;
    expect_gone(&engine).await;
    let more = timeout(Duration::from_millis(300), node.answer()).await;
    assert!(more.is_err(), "unexpected {more:?}");
}

#[tokio::test]
async fn a_cloud_worker_says_why_it_could_not_start() {
    let gateway = listen("127.0.0.1:0");
    let gateway_url = format!("http://{}", gateway.local_addr().unwrap());
    let refusing = Storage::refusing(DENIED.to_string()).await;
    let working = Storage::start().await;
    let workplace = Workplace::with_cached_weights("bad-engine");
    std::fs::write(workplace.dir.join("engine.sh"), "#!/bin/sh\nexit 3\n").unwrap();
    let empty = Workplace::new("denied-download");
    let exited = "inference engine exited prematurely with exit status: 3";
    for (workplace, storage, expected) in [
        (&empty, &refusing, DENIED_DOWNLOAD),
        (&workplace, &working, exited),
    ] {
        // With a tunnel, and with an address of its own
        for tunnel in ["1", "0"] {
            let mut worker = cloud_worker(&gateway_url, storage, 600);
            let worker = workplace.run(worker.env("WORKER_USE_TUNNEL", tunnel));
            let (mut connection, reason) = next_failed_start(&gateway).await;
            assert_eq!(reason, expected);
            let taken = answer("200 OK");
            connection.write_all(taken.as_bytes()).await.unwrap();
            assert_fails_within(5, worker).await;
        }
    }
}

/// The Gateway keeps what a cloud worker says from its clients, but not what a standby node says.
#[tokio::test]
async fn only_a_cloud_worker_quotes_an_engine_that_could_not_start() {
    let storage = Storage::start().await;
    let exited = "inference engine exited prematurely with exit status: 3";
    let quoted = "0.00.200.000 E llama_model_load: the file is cut off; \
                  0.00.400.000 E srv  server_run_i: exiting";
    let whole_output = [
        "0.00.100.000 I srv    load_model: loading model '/a/path'\n",
        "0.00.200.000 E llama_model_load: the file is cut off\n",
        "0.00.300.000 I srv    operator(): cleaning up before exit...\n",
        "0.00.400.000 E srv  server_run_i: exiting",
    ];

    let workplace = Workplace::with_cached_weights("quoted-engine");
    std::fs::write(workplace.dir.join("engine.sh"), FAILING_ENGINE).unwrap();
    let gateway = listen("127.0.0.1:0");
    let gateway_url = format!("http://{}", gateway.local_addr().unwrap());
    let mut worker = cloud_worker(&gateway_url, &storage, 600);
    let worker = workplace.run(workplace.logged(&mut worker));
    let (connection, reason) = next_failed_start(&gateway).await;
    assert_eq!(reason, format!("{exited}: {quoted}"));
    drop(connection);
    assert_fails_within(5, worker).await;
    let log = workplace.log();
    assert!(log.contains(&whole_output.concat()), "{log}");

    let _worker = workplace.run(workplace.logged(&mut standby_worker(&gateway)));
    let mut node = Tunnel::of_standby_node(&gateway).await;
    node.spawn_engine("start", &storage).await;
    match node.answer().await {
        NodeToGatewayFrame::EngineError { message, .. } => assert_eq!(message, exited),
        other => panic!("expected an error, got {other:?}"),
    }
    let log = workplace.log();
    assert!(log.contains(&whole_output.concat()), "{log}");
}

#[tokio::test]
async fn a_cloud_worker_does_not_quote_an_engine_that_ends_later() {
    let storage = Storage::start().await;
    let gateway = listen("127.0.0.1:0");
    let gateway_url = format!("http://{}", gateway.local_addr().unwrap());
    for (name, last_words) in [
        ("engine-exits", "error in the request: hello\n"),
        ("engine-is-stopped", "the engine cleans up\n"),
    ] {
        let workplace = Workplace::with_ready_engine(name);
        let mut worker = cloud_worker(&gateway_url, &storage, 600);
        let worker = workplace.run(workplace.logged(&mut worker));
        let mut tunnel = Tunnel::of_cloud_worker(&gateway).await;
        let engine = workplace.next_engine().await;
        if name == "engine-exits" {
            tunnel.request("exit before the reply").await;
            let reason = "the engine stopped (exit status: 3)";
            tunnel.expect_report(reason).await;
            drop(tunnel);
            assert_ends_with_its_engine(worker, &engine).await;
        } else {
            drop(tunnel);
            assert_stops_with_its_engine(worker, &engine).await;
        }
        // The operator finds everything in the worker's log
        let log = workplace.log();
        assert!(log.contains(last_words), "{log}");
        assert!(log.contains("GET /health"), "{log}");
    }
}

#[tokio::test]
async fn a_cloud_worker_ends_as_usual_when_its_report_is_not_taken() {
    let storage = Storage::refusing(DENIED.to_string()).await;
    let workplace = Workplace::new("report-not-taken");
    let gateway = listen("127.0.0.1:0");
    let address = gateway.local_addr().unwrap();
    // The first is what an older Gateway says
    for status in ["404 Not Found", "401 Unauthorized", "500 Broken"] {
        let worker = workplace.run_in_the_cloud(address, &storage, 600);
        let (mut connection, _) = next_failed_start(&gateway).await;
        connection
            .write_all(answer(status).as_bytes())
            .await
            .unwrap();
        assert_fails_within(5, worker).await;
    }
    // The connection breaks off
    let worker = workplace.run_in_the_cloud(address, &storage, 600);
    drop(next_failed_start(&gateway).await);
    assert_fails_within(5, worker).await;
    // Nobody is there
    for nowhere in ["http://127.0.0.1:1", "no address"] {
        let worker = workplace.run(&mut cloud_worker(nowhere, &storage, 600));
        assert_fails_within(5, worker).await;
    }
}

#[tokio::test]
async fn a_cloud_worker_waits_only_a_while_for_its_report_to_be_taken() {
    let storage = Storage::refusing(DENIED.to_string()).await;
    let workplace = Workplace::new("silent-gateway");
    let gateway = listen("127.0.0.1:0");
    let address = gateway.local_addr().unwrap();
    let worker = workplace.run_in_the_cloud(address, &storage, 600);
    let _connection = next_failed_start(&gateway).await;
    let waiting = Instant::now();
    let to_stop = workplace.run_in_the_cloud(address, &storage, 600);
    let _another = next_failed_start(&gateway).await;

    // The provider wants its machine back
    let pid = to_stop.id().unwrap().to_string();
    let signal = Command::new("/bin/kill").arg(pid).status().await;
    assert!(signal.unwrap().success());
    assert_fails_within(5, to_stop).await;

    assert_fails_within(12, worker).await;
    assert!(waiting.elapsed() > Duration::from_secs(8));
}

/// A server with a certificate that only the file `certificate` vouches for.
async fn server_with_certificate(certificate: &Path, names: &str) -> TlsAcceptor {
    let [config, key] = ["config", "key"].map(|name| certificate.with_extension(name));
    let settings = format!(
        "[req]\nprompt = no\ndistinguished_name = name\nx509_extensions = extensions\n\
         [name]\nCN = server\n[extensions]\nsubjectAltName = {names}\n"
    );
    std::fs::write(&config, settings).unwrap();
    let made = Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
        ])
        .arg("-config")
        .arg(&config)
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(certificate)
        .output()
        .await
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let identity = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_file(certificate).unwrap()],
            PrivateKeyDer::from_pem_file(&key).unwrap(),
        )
        .unwrap();
    TlsAcceptor::from(Arc::new(identity))
}

/// The worker looks for the files of the AWS emulator in its current folder, and that can be anybody's.
/// So they must not count for a storage on another machine.
#[tokio::test]
async fn a_worker_trusts_the_emulators_certificate_only_for_its_own_machine() {
    let workplace = Workplace::new("emulator-certificate");
    let emulator = workplace.dir.join(".data/aws-emulator/9297");
    std::fs::create_dir_all(&emulator).unwrap();
    let names = "IP:127.0.0.1, IP:0.0.0.0, DNS:localhost";
    let server = server_with_certificate(&emulator.join("ca.pem"), names).await;
    let keys = "aws_access_key_id = EMULATOR\naws_secret_access_key = made-up\n";
    std::fs::write(emulator.join("emulator_credentials"), keys).unwrap();

    // Who has signed the first request of an upload to this host, or why there was none
    let signer = async |host: &str, variables: &[(&str, &str)]| {
        let storage = listen("127.0.0.1:0");
        let port = storage.local_addr().unwrap().port();
        let mut upload = Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent"));
        upload
            .args(["seed-s3", "engine.sh", "s3://weights/model.gguf"])
            .current_dir(&workplace.dir)
            .env_clear()
            .env("AWS_ENDPOINT_URL", format!("https://{host}:{port}"))
            .envs(variables.iter().copied());
        let _upload = workplace.run(&mut upload);
        let connection = timeout(PATIENCE, accept(&storage)).await;
        let connection = connection.expect("the worker has not connected");
        let mut connection = server.accept(connection).await.map_err(|e| e.to_string())?;
        let mut request = [0u8; 8192];
        let length = connection.read(&mut request).await.unwrap();
        let request = String::from_utf8_lossy(&request[..length]).to_string();
        let (_, signed) = request.split_once("Credential=").expect("not signed");
        Ok::<_, String>(signed.split('/').next().unwrap().to_string())
    };

    assert_eq!(signer("127.0.0.1", &[]).await.unwrap(), "EMULATOR");
    assert_eq!(signer("localhost", &[]).await.unwrap(), "EMULATOR");

    // This address leads to the same server, but stands for one on another machine
    let own = [
        ("AWS_ACCESS_KEY_ID", "OWN"),
        ("AWS_SECRET_ACCESS_KEY", "made-up"),
        ("AWS_CA_BUNDLE", ".data/aws-emulator/9297/ca.pem"),
    ];
    let refused = signer("0.0.0.0", &own[..2]).await;
    assert!(
        refused.as_ref().is_err_and(|e| e.contains("UnknownCA")),
        "{refused:?}"
    );
    assert_eq!(signer("0.0.0.0", &own).await.unwrap(), "OWN");
}

#[tokio::test]
async fn a_cloud_worker_reports_to_a_gateway_with_a_certificate_of_its_own() {
    let storage = Storage::refusing(DENIED.to_string()).await;
    let workplace = Workplace::new("own-certificate");
    let certificate = workplace.dir.join("cert.pem");
    let server = server_with_certificate(&certificate, "IP:127.0.0.1").await;
    // Something else in the same file does no harm
    let mut bundle = std::fs::read_to_string(&certificate).unwrap();
    bundle
        .push_str("-----BEGIN CERTIFICATE-----\nbm8gY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n");
    std::fs::write(&certificate, bundle).unwrap();

    let gateway = listen("127.0.0.1:0");
    let gateway_url = format!("https://{}", gateway.local_addr().unwrap());
    let mut worker = cloud_worker(&gateway_url, &storage, 600);
    let worker = workplace.run(worker.env("TUNNEL_CA_BUNDLE", &certificate));
    let connection = timeout(PATIENCE, accept(&gateway)).await.unwrap();
    let mut connection = server.accept(connection).await.unwrap();
    assert_eq!(failed_start(&mut connection).await, DENIED_DOWNLOAD);
    let taken = answer("200 OK");
    connection.write_all(taken.as_bytes()).await.unwrap();
    assert_fails_within(5, worker).await;
}

#[tokio::test]
async fn a_cloud_worker_comes_back_with_its_model_loaded() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_ready_engine("comes-back");
    let gateway = listen("127.0.0.1:0");
    let address = gateway.local_addr().unwrap();
    let worker = workplace.run_in_the_cloud(address, &storage, 600);
    let tunnel = Tunnel::of_cloud_worker(&gateway).await;
    let engine = workplace.next_engine().await;

    // The Gateway restarts, and the worker tries in vain while it is away
    drop((tunnel, gateway));
    sleep(Duration::from_millis(1500)).await;
    let gateway = listen(address);
    let mut tunnel = Tunnel::of_cloud_worker(&gateway).await;
    tunnel.request("hello").await;
    tunnel.expect_some_text().await;
    assert!(is_running(&engine).await);
    assert!(!workplace.dir.join("engine.pid").exists());
    drop(tunnel);
    assert_stops_with_its_engine(worker, &engine).await;
}

#[tokio::test]
async fn a_cloud_worker_ends_when_the_gateway_refuses_it() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_ready_engine("refused");
    let gateway = listen("127.0.0.1:0");
    let worker = workplace.run_in_the_cloud(gateway.local_addr().unwrap(), &storage, 600);
    let mut tunnel = Tunnel::of_cloud_worker(&gateway).await;
    let engine = workplace.next_engine().await;
    tunnel.close(CloseCode::Policy).await;
    assert_ends_with_its_engine(worker, &engine).await;
}

#[tokio::test]
async fn a_cloud_worker_ends_when_the_gateway_stays_away() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_ready_engine("stays-away");
    let gateway = listen("127.0.0.1:0");
    let worker = workplace.run_in_the_cloud(gateway.local_addr().unwrap(), &storage, 2);
    let tunnel = Tunnel::of_cloud_worker(&gateway).await;
    let engine = workplace.next_engine().await;

    let lost = Instant::now();
    drop(tunnel);
    let another_try = timeout(PATIENCE, accept(&gateway)).await;
    drop((
        another_try.expect("the worker has not tried again"),
        gateway,
    ));
    assert_ends_with_its_engine(worker, &engine).await;
    assert!(lost.elapsed() >= Duration::from_secs(2));
}

#[tokio::test]
async fn a_cloud_worker_reports_an_engine_that_crashes_and_ends() {
    let storage = Storage::start().await;
    let gateway = listen("127.0.0.1:0");
    for request in CRASHES {
        let workplace = Workplace::with_ready_engine(&request.replace(' ', "-"));
        let worker = workplace.run_in_the_cloud(gateway.local_addr().unwrap(), &storage, 600);
        let mut tunnel = Tunnel::of_cloud_worker(&gateway).await;
        let engine = workplace.next_engine().await;
        tunnel.request(request).await;
        if request != "crash before the reply" {
            tunnel.expect_some_text().await;
        }
        tunnel.expect_report(KILLED).await;
        drop(tunnel);
        assert_ends_with_its_engine(worker, &engine).await;
    }
}

#[tokio::test]
async fn a_cloud_worker_reports_that_it_was_asked_to_stop() {
    let storage = Storage::start().await;
    let workplace = Workplace::with_ready_engine("asked-to-stop");
    let gateway = listen("127.0.0.1:0");
    let worker = workplace.run_in_the_cloud(gateway.local_addr().unwrap(), &storage, 600);
    let mut tunnel = Tunnel::of_cloud_worker(&gateway).await;
    let engine = workplace.next_engine().await;
    let report = async move {
        tunnel.expect_report("the worker was asked to stop").await;
    };
    tokio::join!(report, assert_stops_with_its_engine(worker, &engine));
}
