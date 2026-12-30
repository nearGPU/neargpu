use crate::{
    engine::{StderrTail, describe_exit},
    sync_and_start_engine,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    GatewayToNodeFrame, NodeRegistrationRequest, NodeToGatewayFrame, WorkerBootstrapPayload,
};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    pin::Pin,
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    process::Child,
    sync::mpsc,
    task::AbortHandle,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async,
    tungstenite::{client::IntoClientRequest, protocol::Message},
};
use tracing::{info, warn};

const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// How long a standby node keeps the replies of an engine that has gone open for its `EngineExited`.
const ENGINE_EXIT_WAIT: Duration = Duration::from_secs(10);

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}
type BoxedStream = Pin<Box<dyn AsyncReadWrite>>;
type ActiveStreamMap = Arc<Mutex<HashMap<String, AbortHandle>>>;

pub fn resolve_engine_stop_grace() -> Duration {
    let secs = std::env::var("ENGINE_STOP_GRACE_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(12);
    Duration::from_secs(secs)
}

pub fn resolve_upstream_header_timeout() -> Duration {
    let secs = std::env::var("UPSTREAM_HEADER_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(600);
    Duration::from_secs(secs)
}

pub fn resolve_upstream_stream_idle_timeout() -> Duration {
    let secs = std::env::var("UPSTREAM_STREAM_IDLE_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(300);
    Duration::from_secs(secs)
}

pub async fn terminate_child_gracefully(child: &mut Child, grace: Duration) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    #[cfg(unix)]
    if !grace.is_zero()
        && let Some(pid) = child.id()
    {
        let sent_term = std::process::Command::new("/bin/kill")
            .args(["-s", "TERM", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if sent_term {
            if tokio::time::timeout(grace, child.wait()).await.is_ok() {
                return;
            }
            warn!(
                pid = pid,
                grace_ms = grace.as_millis() as u64,
                "child engine did not exit within SIGTERM grace window; escalating to SIGKILL"
            );
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

pub struct SpawnedLocalEngine {
    pub base_url: String,
    pub child: Option<Child>,
    pub companion_child: Option<Child>,
    pub soft_release_on_stop: bool,
    pub stderr_tail: Option<StderrTail>,
}

/// Waits until a process has ended, or forever when there is none.
async fn end_of(child: &mut Option<Child>) -> io::Result<ExitStatus> {
    match child {
        Some(child) => child.wait().await,
        None => std::future::pending().await,
    }
}

impl SpawnedLocalEngine {
    pub fn from_running(running: crate::engine::RunningEngine) -> Self {
        Self {
            base_url: running.base_url,
            child: Some(running.child),
            companion_child: running.companion_child,
            soft_release_on_stop: running.soft_release_on_stop,
            stderr_tail: running.stderr_tail,
        }
    }

    /// Waits until one of the engine's processes ends without having been asked to, and says how.
    pub async fn exited(&mut self) -> String {
        let status = tokio::select! {
            status = end_of(&mut self.child) => status,
            status = end_of(&mut self.companion_child) => status,
        };
        match status {
            Ok(status) => {
                let how = describe_exit(status, self.stderr_tail.as_mut()).await;
                format!("the engine {how}")
            }
            Err(err) => format!("the engine cannot be watched: {err}"),
        }
    }

    pub async fn stop(&mut self) {
        self.stop_with_grace(resolve_engine_stop_grace()).await;
    }

    pub async fn stop_with_grace(&mut self, grace: Duration) {
        let is_running = self
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        if self.soft_release_on_stop
            && is_running
            && (self.base_url.starts_with("http://") || self.base_url.starts_with("https://"))
        {
            let release_url = format!("{}/v1/memory/release", self.base_url.trim_end_matches('/'));
            if let Ok(client) = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
            {
                match client.post(&release_url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        info!(
                            release_url = %release_url,
                            "flushed Splash engine state via POST /v1/memory/release"
                        );
                    }
                    Ok(resp) => {
                        warn!(
                            release_url = %release_url,
                            status = resp.status().as_u16(),
                            "Splash /v1/memory/release returned non-success status before stop"
                        );
                    }
                    Err(err) => {
                        warn!(
                            release_url = %release_url,
                            error = %err,
                            "Splash /v1/memory/release request failed before stop"
                        );
                    }
                }
            }
        }

        if let Some(ref mut child) = self.child {
            terminate_child_gracefully(child, grace).await;
        }
        self.child = None;
        if let Some(ref mut comp) = self.companion_child {
            terminate_child_gracefully(comp, grace).await;
        }
        self.companion_child = None;
    }
}

#[async_trait]
pub trait LocalEngineSpawner: Send + Sync {
    async fn spawn_engine(&self, bootstrap: &WorkerBootstrapPayload) -> Result<SpawnedLocalEngine>;
}

pub struct RealS3EngineSpawner {
    pub cache_dir: PathBuf,
}

#[async_trait]
impl LocalEngineSpawner for RealS3EngineSpawner {
    async fn spawn_engine(&self, bootstrap: &WorkerBootstrapPayload) -> Result<SpawnedLocalEngine> {
        let running = sync_and_start_engine(bootstrap, &self.cache_dir).await?;
        Ok(SpawnedLocalEngine::from_running(running))
    }
}

pub fn normalize_tunnel_ws_url(gateway_url: &str) -> String {
    let trimmed = gateway_url.trim().trim_end_matches('/');
    let with_scheme = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        format!("ws://{trimmed}")
    };

    if with_scheme.ends_with("/internal/tunnel") {
        with_scheme
    } else {
        format!("{with_scheme}/internal/tunnel")
    }
}

async fn open_transport_stream(ws_url: &str) -> Result<BoxedStream> {
    let uri: http::Uri = ws_url.parse().context("invalid tunnel WebSocket URL")?;
    let scheme = uri.scheme_str().unwrap_or("ws");
    let host = uri
        .host()
        .ok_or_else(|| anyhow!("missing host in WebSocket URL '{ws_url}'"))?;
    let port = uri
        .port_u16()
        .unwrap_or_else(|| if scheme == "wss" { 443 } else { 80 });

    let tcp = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("failed connecting TCP to {host}:{port}"))?;

    if scheme == "wss" {
        let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Ok(ca_path) =
            std::env::var("TUNNEL_CA_BUNDLE").or_else(|_| std::env::var("AWS_CA_BUNDLE"))
            && let Ok(pem_bytes) = std::fs::read(&ca_path)
        {
            for cert in CertificateDer::pem_slice_iter(&pem_bytes).flatten() {
                let _ = roots.add(cert);
            }
        }

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| anyhow!("invalid TLS server name '{host}'"))?;
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .context("TLS handshake failed on wss:// tunnel")?;
        Ok(Box::pin(tls_stream))
    } else {
        Ok(Box::pin(tcp))
    }
}

struct TunnelHttpForwardParams {
    stream_id: String,
    path: String,
    headers: Vec<(String, String)>,
    body_b64: String,
    header_timeout: Duration,
    stream_idle_timeout: Duration,
    engine_exit_wait: Duration,
}

/// Asks for the engine's health page and waits for the first byte of any answer.
async fn ask_engine(base_url: &str) -> io::Result<u8> {
    let address = base_url.trim_start_matches("http://").trim_end_matches('/');
    let mut engine = TcpStream::connect(address).await?;
    engine.write_all(b"GET /health HTTP/1.0\r\n\r\n").await?;
    engine.read_u8().await
}

/// Waits when the engine gives no answers any more. Its connections close a moment before the process has
/// ended, and a reply that ends right then would leave the client without the reason.
async fn wait_if_engine_has_gone(base_url: &str, engine_exit_wait: Duration) {
    let answer = tokio::time::timeout(Duration::from_secs(1), ask_engine(base_url)).await;
    if let Ok(Err(_)) = answer {
        tokio::time::sleep(engine_exit_wait).await;
    }
}

async fn forward_http_request_to_local_engine(
    http: reqwest::Client,
    local_base_url: String,
    out_tx: mpsc::UnboundedSender<NodeToGatewayFrame>,
    params: TunnelHttpForwardParams,
) {
    let TunnelHttpForwardParams {
        stream_id,
        path,
        headers,
        body_b64,
        header_timeout,
        stream_idle_timeout,
        engine_exit_wait,
    } = params;

    let body_bytes = match BASE64.decode(body_b64.as_bytes()) {
        Ok(b) => b,
        Err(err) => {
            let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                stream_id,
                error: Some(format!("invalid base64 request body: {err}")),
            });
            return;
        }
    };

    let url = format!("{}{}", local_base_url.trim_end_matches('/'), path);
    let mut req = http.post(&url).body(body_bytes);
    for (k, v) in headers {
        req = req.header(k, v);
    }

    let resp = match tokio::time::timeout(header_timeout, req.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            wait_if_engine_has_gone(&local_base_url, engine_exit_wait).await;
            let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                stream_id,
                error: Some(format!("local engine request failed: {err}")),
            });
            return;
        }
        Err(_) => {
            let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                stream_id,
                error: Some(format!(
                    "timed out waiting {:.1}s for local engine response headers",
                    header_timeout.as_secs_f64()
                )),
            });
            return;
        }
    };

    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let server = resp
        .headers()
        .get(reqwest::header::SERVER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if out_tx
        .send(NodeToGatewayFrame::HttpResponseHead {
            stream_id: stream_id.clone(),
            status,
            content_type,
            server,
        })
        .is_err()
    {
        return;
    }

    // Since HTTP/1.1, a reply that breaks off can be told from one that is complete
    let ends_by_closing = resp.version() < reqwest::Version::HTTP_11;
    let mut byte_stream = resp.bytes_stream();
    loop {
        match tokio::time::timeout(stream_idle_timeout, byte_stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if out_tx
                    .send(NodeToGatewayFrame::HttpResponseChunk {
                        stream_id: stream_id.clone(),
                        chunk_b64: BASE64.encode(&chunk),
                    })
                    .is_err()
                {
                    return;
                }
            }
            Ok(Some(Err(err))) => {
                wait_if_engine_has_gone(&local_base_url, engine_exit_wait).await;
                let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                    stream_id,
                    error: Some(format!("local engine stream read error: {err}")),
                });
                return;
            }
            Ok(None) => break,
            Err(_) => {
                let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                    stream_id,
                    error: Some(format!(
                        "local engine stream stalled for {:.1}s without emitting bytes",
                        stream_idle_timeout.as_secs_f64()
                    )),
                });
                return;
            }
        }
    }

    if ends_by_closing {
        wait_if_engine_has_gone(&local_base_url, engine_exit_wait).await;
    }
    let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
        stream_id,
        error: None,
    });
}

fn spawn_tracked_http_forward(
    active_streams: &ActiveStreamMap,
    http: reqwest::Client,
    local_base_url: String,
    out_tx: mpsc::UnboundedSender<NodeToGatewayFrame>,
    params: TunnelHttpForwardParams,
) {
    let stream_id = params.stream_id.clone();
    let cleanup_id = stream_id.clone();
    let cleanup_map = Arc::clone(active_streams);
    let mut guard = active_streams.lock().unwrap();
    if let Some(prev) = guard.remove(&stream_id) {
        prev.abort();
    }
    let join_handle = tokio::spawn(async move {
        forward_http_request_to_local_engine(http, local_base_url, out_tx, params).await;
        cleanup_map.lock().unwrap().remove(&cleanup_id);
    });
    guard.insert(stream_id, join_handle.abort_handle());
}

fn cancel_tracked_stream(active_streams: &ActiveStreamMap, stream_id: &str) -> bool {
    if let Some(handle) = active_streams.lock().unwrap().remove(stream_id) {
        handle.abort();
        true
    } else {
        false
    }
}

fn abort_all_tracked_streams(active_streams: &ActiveStreamMap) {
    let mut guard = active_streams.lock().unwrap();
    for (_, handle) in guard.drain() {
        handle.abort();
    }
}

pub(crate) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

enum StandbyExit {
    Disconnected,
    Shutdown,
}

/// An engine that is being started while the session goes on. Dropping it gives up the start and
/// ends an engine process that is already running. A download goes on.
struct StartingEngine {
    request_id: String,
    worker_id: String,
    model_id: String,
    start: Pin<Box<dyn Future<Output = Result<SpawnedLocalEngine>> + Send>>,
}

impl StartingEngine {
    fn give_up(self, out_tx: &mpsc::UnboundedSender<NodeToGatewayFrame>) {
        info!(worker_id = %self.worker_id, "giving up the engine start");
        let _ = out_tx.send(NodeToGatewayFrame::EngineError {
            request_id: self.request_id,
            message: "the start was given up".to_string(),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandbyTunnelConfig {
    pub gateway_url: String,
    pub cluster_token: Option<String>,
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    pub peer_addr: Option<String>,
    pub rdma_device: Option<String>,
    pub connect_once: bool,
}

pub async fn run_standby_daemon(
    cfg: StandbyTunnelConfig,
    spawner: Arc<dyn LocalEngineSpawner>,
) -> Result<()> {
    let ws_url = normalize_tunnel_ws_url(&cfg.gateway_url);
    let mut backoff_sec = 1u64;
    // One listener for as long as the node runs. A new one for every wait misses a request that
    // arrives in between, for example while a model is loading.
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        info!(
            ws_url = %ws_url,
            node_id = %cfg.node_id,
            vram_mb = cfg.vram_mb,
            "connecting standby GPU node to Gateway reverse WebSocket tunnel"
        );

        let res =
            run_single_standby_session(&ws_url, &cfg, Arc::clone(&spawner), shutdown.as_mut())
                .await;
        if let Ok(StandbyExit::Shutdown) = res {
            return Ok(());
        }
        if cfg.connect_once {
            return res.map(|_| ());
        }

        if let Err(err) = res {
            warn!(error = %err, backoff_sec = backoff_sec, "standby tunnel disconnected; reconnecting");
        } else {
            info!(
                backoff_sec = backoff_sec,
                "standby tunnel closed; reconnecting"
            );
        }

        tokio::select! {
            _ = &mut shutdown => {
                info!("received shutdown signal, exiting standby daemon");
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_secs(backoff_sec)) => {}
        }
        backoff_sec = (backoff_sec * 2).min(15);
    }
}

async fn run_single_standby_session(
    ws_url: &str,
    cfg: &StandbyTunnelConfig,
    spawner: Arc<dyn LocalEngineSpawner>,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Result<StandbyExit> {
    let mut req = ws_url
        .into_client_request()
        .context("failed building WebSocket upgrade request")?;
    if let Some(ref tok) = cfg.cluster_token
        && !tok.trim().is_empty()
    {
        req.headers_mut()
            .insert("x-cluster-token", http::HeaderValue::from_str(tok.trim())?);
    }

    let connect = async {
        let io_stream = open_transport_stream(ws_url).await?;
        client_async(req, io_stream)
            .await
            .context("WebSocket upgrade handshake failed")
    };
    let (ws_stream, _) = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(StandbyExit::Shutdown),
        connected = connect => connected?,
    };
    let (mut sink, mut stream) = ws_stream.split();

    let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
        node_id: cfg.node_id.clone(),
        hostname: cfg.hostname.clone(),
        vram_mb: cfg.vram_mb,
        peer_addr: cfg.peer_addr.clone(),
        rdma_device: cfg.rdma_device.clone(),
    })?;
    sink.send(Message::Text(hello.into())).await?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NodeToGatewayFrame>();
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let header_timeout = resolve_upstream_header_timeout();
    let stream_idle_timeout = resolve_upstream_stream_idle_timeout();
    let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let mut starting_engine: Option<StartingEngine> = None;
    let mut active_engine: Option<(String, SpawnedLocalEngine)> = None;

    let mut ping_tick = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    ping_tick.tick().await;

    let result: Result<StandbyExit> = loop {
        tokio::select! {
            _ = &mut shutdown => {
                let _ = sink.send(Message::Close(None)).await;
                break Ok(StandbyExit::Shutdown);
            }
            _ = ping_tick.tick() => {
                if let Err(e) = sink.send(Message::Ping(b"node-ping".to_vec().into())).await {
                    break Err(anyhow!("tunnel ping failed: {e}"));
                }
            }
            Some(out_frame) = out_rx.recv() => {
                let txt = serde_json::to_string(&out_frame)?;
                if let Err(e) = sink.send(Message::Text(txt.into())).await {
                    break Err(anyhow!("tunnel send failed: {e}"));
                }
            }
            (started, spawned) = async {
                let spawned = starting_engine.as_mut().unwrap().start.as_mut().await;
                (starting_engine.take().unwrap(), spawned)
            }, if starting_engine.is_some() => {
                let StartingEngine { request_id, worker_id, model_id, .. } = started;
                match spawned {
                    Ok(spawned) => {
                        info!(
                            worker_id = %worker_id,
                            model_id = %model_id,
                            local_base_url = %spawned.base_url,
                            "standby node booted local engine for reverse tunnel"
                        );
                        active_engine = Some((worker_id.clone(), spawned));
                        let _ = out_tx.send(NodeToGatewayFrame::EngineReady {
                            request_id,
                            worker_id,
                            model_id,
                        });
                    }
                    Err(err) => {
                        let _ = out_tx.send(NodeToGatewayFrame::EngineError {
                            request_id,
                            message: format!("{err:#}"),
                        });
                    }
                }
            }
            message = async {
                active_engine.as_mut().unwrap().1.exited().await
            }, if active_engine.is_some() => {
                let (worker_id, mut engine) = active_engine.take().unwrap();
                warn!(worker_id = %worker_id, "{message}");
                let report = NodeToGatewayFrame::EngineExited { worker_id, message };
                let sent = sink.send(Message::Text(serde_json::to_string(&report)?.into())).await;
                engine.stop().await;
                if let Err(e) = sent {
                    break Err(anyhow!("tunnel send failed: {e}"));
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt) else {
                            continue;
                        };
                        match frame {
                            GatewayToNodeFrame::SpawnEngine { request_id, worker_id, bootstrap } => {
                                abort_all_tracked_streams(&active_streams);
                                if let Some(starting) = starting_engine.take() {
                                    starting.give_up(&out_tx);
                                }
                                if let Some((_, mut prev)) = active_engine.take() {
                                    prev.stop().await;
                                }
                                let spawner = Arc::clone(&spawner);
                                starting_engine = Some(StartingEngine {
                                    request_id,
                                    worker_id,
                                    model_id: bootstrap.model_id.clone(),
                                    start: Box::pin(async move {
                                        spawner.spawn_engine(&bootstrap).await
                                    }),
                                });
                            }
                            GatewayToNodeFrame::StopEngine { request_id, worker_id } => {
                                abort_all_tracked_streams(&active_streams);
                                if let Some(starting) = starting_engine.take() {
                                    starting.give_up(&out_tx);
                                }
                                if let Some((_, mut eng)) = active_engine.take() {
                                    info!(worker_id = %worker_id, "stopping standby local engine to free GPU memory");
                                    eng.stop().await;
                                }
                                let _ = out_tx.send(NodeToGatewayFrame::EngineStopped {
                                    request_id,
                                    worker_id,
                                });
                            }
                            GatewayToNodeFrame::HttpRequest { stream_id, path, headers, body_b64 } => {
                                if let Some((_, ref eng)) = active_engine {
                                    spawn_tracked_http_forward(
                                        &active_streams,
                                        http.clone(),
                                        eng.base_url.clone(),
                                        out_tx.clone(),
                                        TunnelHttpForwardParams {
                                            stream_id,
                                            path,
                                            headers,
                                            body_b64,
                                            header_timeout,
                                            stream_idle_timeout,
                                            engine_exit_wait: ENGINE_EXIT_WAIT,
                                        },
                                    );
                                } else {
                                    let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                                        stream_id,
                                        error: Some("standby node has no active local inference engine".to_string()),
                                    });
                                }
                            }
                            GatewayToNodeFrame::CancelHttpRequest { stream_id } => {
                                if cancel_tracked_stream(&active_streams, &stream_id) {
                                    info!(
                                        stream_id = %stream_id,
                                        "aborted in-flight local engine HTTP stream on client disconnect"
                                    );
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break Ok(StandbyExit::Disconnected),
                    Some(Err(e)) => break Err(anyhow!("WebSocket read error: {e}")),
                    _ => {}
                }
            }
        }
    };

    abort_all_tracked_streams(&active_streams);
    if let Some((_, mut eng)) = active_engine.take() {
        eng.stop().await;
    }
    result
}

pub async fn run_ephemeral_worker_tunnel(
    gateway_url: &str,
    cluster_token: Option<&str>,
    registration: NodeRegistrationRequest,
    mut engine: SpawnedLocalEngine,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Result<()> {
    let ws_url = normalize_tunnel_ws_url(gateway_url);
    let mut req = ws_url.as_str().into_client_request()?;
    if let Some(tok) = cluster_token
        && !tok.trim().is_empty()
    {
        req.headers_mut()
            .insert("x-cluster-token", http::HeaderValue::from_str(tok.trim())?);
    }

    let io_stream = open_transport_stream(&ws_url).await?;
    let (ws_stream, _) = client_async(req, io_stream).await?;
    let (mut sink, mut stream) = ws_stream.split();

    let hello = serde_json::to_string(&NodeToGatewayFrame::EphemeralHello { registration })?;
    sink.send(Message::Text(hello.into())).await?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NodeToGatewayFrame>();
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let header_timeout = resolve_upstream_header_timeout();
    let stream_idle_timeout = resolve_upstream_stream_idle_timeout();
    let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let mut ping_tick = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    ping_tick.tick().await;

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                let _ = sink.send(Message::Close(None)).await;
                break;
            }
            _ = ping_tick.tick() => {
                if sink.send(Message::Ping(b"wrk-ping".to_vec().into())).await.is_err() {
                    break;
                }
            }
            Some(frame) = out_rx.recv() => {
                if let Ok(txt) = serde_json::to_string(&frame)
                    && sink.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<GatewayToNodeFrame>(&txt) {
                            Ok(GatewayToNodeFrame::HttpRequest { stream_id, path, headers, body_b64 }) => {
                                spawn_tracked_http_forward(
                                    &active_streams,
                                    http.clone(),
                                    engine.base_url.clone(),
                                    out_tx.clone(),
                                    TunnelHttpForwardParams {
                                        stream_id,
                                        path,
                                        headers,
                                        body_b64,
                                        header_timeout,
                                        stream_idle_timeout,
                                        // Nobody reports it here
                                        engine_exit_wait: Duration::ZERO,
                                    },
                                );
                            }
                            Ok(GatewayToNodeFrame::CancelHttpRequest { stream_id })
                                if cancel_tracked_stream(&active_streams, &stream_id) =>
                            {
                                info!(
                                    stream_id = %stream_id,
                                    "aborted in-flight ephemeral tunnel HTTP stream on client disconnect"
                                );
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    abort_all_tracked_streams(&active_streams);
    engine.stop().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use neargpu_protocol::{EngineKind, ModelEngineConfig};
    use tokio::{net::TcpListener, process::Command};
    use tokio_tungstenite::accept_async;

    async fn drain_http_request(socket: &mut TcpStream) {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        let mut header_end = None;
        while header_end.is_none() {
            match socket.read(&mut tmp).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                }
            }
        }
        let h_end = header_end.unwrap();
        let headers_str = String::from_utf8_lossy(&buf[..h_end]);
        let content_len = headers_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body_read = buf.len().saturating_sub(h_end);
        while body_read < content_len {
            match socket.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => body_read += n,
            }
        }
    }

    async fn write_http_chunk(socket: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
        let header = format!("{:x}\r\n", data.len());
        socket.write_all(header.as_bytes()).await?;
        socket.write_all(data).await?;
        socket.write_all(b"\r\n").await?;
        socket.flush().await
    }

    #[tokio::test]
    async fn graceful_stop_escalates_to_sigkill_when_child_ignores_sigterm() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ngpu-sigkill-escalation-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&tmp_dir).await.unwrap();
        let ready_file = tmp_dir.join("sigign.ready");

        let child = Command::new("python3")
            .arg("-c")
            .arg(
                "import signal, sys, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); \
                 open(sys.argv[1], 'w').write('ready'); time.sleep(30)",
            )
            .arg(&ready_file)
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !ready_file.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for SIG_IGN child readiness"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut spawned = SpawnedLocalEngine {
            base_url: "http://127.0.0.1:1".to_string(),
            child: Some(child),
            companion_child: None,
            soft_release_on_stop: false,
            stderr_tail: None,
        };

        let started = tokio::time::Instant::now();
        spawned.stop_with_grace(Duration::from_millis(200)).await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "expected escalation from SIGTERM to SIGKILL after 200ms grace"
        );
        assert!(spawned.child.is_none());

        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }

    #[tokio::test]
    async fn an_engine_has_stopped_when_either_of_its_processes_ends() {
        let process = |script: &str| {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", script]).kill_on_drop(true);
            Some(shell.spawn().unwrap())
        };
        for (main, companion) in [("exit 3", "exec sleep 30"), ("exec sleep 30", "exit 3")] {
            let mut engine = SpawnedLocalEngine {
                base_url: "http://127.0.0.1:1".to_string(),
                child: process(main),
                companion_child: process(companion),
                soft_release_on_stop: false,
                stderr_tail: None,
            };
            let exit = tokio::time::timeout(Duration::from_secs(5), engine.exited()).await;
            assert_eq!(exit.unwrap(), "the engine stopped (exit status: 3)");
            engine.stop_with_grace(Duration::from_millis(500)).await;
        }
    }

    #[tokio::test]
    async fn forward_http_request_streams_past_per_chunk_timeout_and_fails_on_chunk_silence() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // Request 1: 4 chunks spaced 100ms apart (~400ms total > 250ms per-chunk idle timeout)
            let (mut sock1, _) = listener.accept().await.unwrap();
            drain_http_request(&mut sock1).await;
            sock1
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for idx in 0..4 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let msg = format!("data: {{\"idx\":{idx}}}\n\n");
                write_http_chunk(&mut sock1, msg.as_bytes()).await.unwrap();
            }
            sock1.write_all(b"0\r\n\r\n").await.unwrap();
            let _ = sock1.shutdown().await;

            // Request 2: 1 chunk then stalls for 600ms (> 180ms per-chunk idle timeout)
            let (mut sock2, _) = listener.accept().await.unwrap();
            drain_http_request(&mut sock2).await;
            sock2
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            write_http_chunk(&mut sock2, b"data: {\"idx\":0}\n\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
        });

        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let base_url = format!("http://{addr}");

        // 1. Steady stream exceeds single-chunk timeout in total duration yet succeeds cleanly
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        forward_http_request_to_local_engine(
            http.clone(),
            base_url.clone(),
            tx1,
            TunnelHttpForwardParams {
                stream_id: "steady-1".to_string(),
                path: "/v1/chat/completions".to_string(),
                headers: vec![("content-type".to_string(), "application/json".to_string())],
                body_b64: BASE64.encode(b"{}"),
                header_timeout: Duration::from_secs(2),
                stream_idle_timeout: Duration::from_millis(250),
                engine_exit_wait: Duration::ZERO,
            },
        )
        .await;

        let mut chunks_decoded = String::new();
        let mut saw_clean_end = false;
        while let Some(frame) = rx1.recv().await {
            match frame {
                NodeToGatewayFrame::HttpResponseHead { status, .. } => assert_eq!(status, 200),
                NodeToGatewayFrame::HttpResponseChunk { chunk_b64, .. } => {
                    let bytes = BASE64.decode(chunk_b64.as_bytes()).unwrap();
                    chunks_decoded.push_str(&String::from_utf8(bytes).unwrap());
                }
                NodeToGatewayFrame::HttpResponseEnd { error, .. } => {
                    assert!(error.is_none(), "expected clean stream end, got {error:?}");
                    saw_clean_end = true;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert!(saw_clean_end);
        assert!(chunks_decoded.contains("\"idx\":3"));

        // 2. Stalled stream terminates once chunk silence exceeds stream_idle_timeout
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        forward_http_request_to_local_engine(
            http,
            base_url,
            tx2,
            TunnelHttpForwardParams {
                stream_id: "stalled-2".to_string(),
                path: "/v1/chat/completions".to_string(),
                headers: vec![],
                body_b64: BASE64.encode(b"{}"),
                header_timeout: Duration::from_secs(2),
                stream_idle_timeout: Duration::from_millis(180),
                engine_exit_wait: Duration::ZERO,
            },
        )
        .await;

        let mut end_error: Option<String> = None;
        while let Some(frame) = rx2.recv().await {
            if let NodeToGatewayFrame::HttpResponseEnd { error, .. } = frame {
                end_error = error;
            }
        }
        let err_msg = end_error.expect("expected stalled stream error");
        assert!(
            err_msg.contains("stalled"),
            "expected silence timeout message, got '{err_msg}'"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn standby_session_aborts_local_engine_stream_immediately_on_cancel_http_request() {
        let engine_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine_addr = engine_listener.local_addr().unwrap();
        let (disconnected_tx, disconnected_rx) = tokio::sync::oneshot::channel::<()>();

        let engine_srv = tokio::spawn(async move {
            let (mut sock, _) = engine_listener.accept().await.unwrap();
            drain_http_request(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
            write_http_chunk(&mut sock, b"data: {\"delta\":\"hello\"}\n\n")
                .await
                .unwrap();

            // Wait until reqwest drops the connection on CancelHttpRequest
            let mut probe = [0u8; 64];
            let _ = sock.read(&mut probe).await;
            let _ = disconnected_tx.send(());
        });

        struct StaticUrlSpawner {
            base_url: String,
        }
        #[async_trait]
        impl LocalEngineSpawner for StaticUrlSpawner {
            async fn spawn_engine(
                &self,
                _bootstrap: &WorkerBootstrapPayload,
            ) -> Result<SpawnedLocalEngine> {
                Ok(SpawnedLocalEngine {
                    base_url: self.base_url.clone(),
                    child: None,
                    companion_child: None,
                    soft_release_on_stop: false,
                    stderr_tail: None,
                })
            }
        }

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let gw_task = tokio::spawn(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let ws = accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();

            // 1. StandbyHello
            let Some(Ok(Message::Text(hello_txt))) = stream.next().await else {
                panic!("missing StandbyHello");
            };
            let hello: NodeToGatewayFrame = serde_json::from_str(&hello_txt).unwrap();
            assert!(matches!(hello, NodeToGatewayFrame::StandbyHello { .. }));

            // 2. SpawnEngine -> EngineReady
            let spawn_cmd = GatewayToNodeFrame::SpawnEngine {
                request_id: "req-spawn".to_string(),
                worker_id: "wrk-cancel-test".to_string(),
                bootstrap: Box::new(WorkerBootstrapPayload {
                    deployment_id: "dep-1".to_string(),
                    model_id: "qwen-splash".to_string(),
                    s3_uri: "s3://weights/qwen.gguf".to_string(),
                    s3_endpoint_url: None,
                    s3_region: "us-east-1".to_string(),
                    s3_access_key_id: None,
                    s3_secret_access_key: None,
                    engine: EngineKind::Splash,
                    vram_required_mb: 4096,
                    engine_config: ModelEngineConfig {
                        context_length: 32768,
                        tool_call_grammar: true,
                        cache_reuse_tokens: 256,
                        speculative_decoding: None,
                        extra_args: vec![],
                    },
                    lora_adapters: vec![],
                    gang: None,
                    gateway_control_url: format!("http://{ws_addr}"),
                    join_token: "join-1".to_string(),
                    worker_id: None,
                    cluster_token: None,
                }),
            };
            sink.send(Message::Text(
                serde_json::to_string(&spawn_cmd).unwrap().into(),
            ))
            .await
            .unwrap();

            let Some(Ok(Message::Text(ready_txt))) = stream.next().await else {
                panic!("missing EngineReady");
            };
            assert!(matches!(
                serde_json::from_str::<NodeToGatewayFrame>(&ready_txt).unwrap(),
                NodeToGatewayFrame::EngineReady { .. }
            ));

            // 3. Start streaming HTTP request
            let http_req = GatewayToNodeFrame::HttpRequest {
                stream_id: "stream-cancel-42".to_string(),
                path: "/v1/chat/completions".to_string(),
                headers: vec![("content-type".to_string(), "application/json".to_string())],
                body_b64: BASE64.encode(b"{\"stream\":true}"),
            };
            sink.send(Message::Text(
                serde_json::to_string(&http_req).unwrap().into(),
            ))
            .await
            .unwrap();

            // Wait for HttpResponseHead and first HttpResponseChunk
            let mut saw_first_chunk = false;
            while !saw_first_chunk {
                if let Some(Ok(Message::Text(txt))) = stream.next().await {
                    let frame: NodeToGatewayFrame = serde_json::from_str(&txt).unwrap();
                    if matches!(frame, NodeToGatewayFrame::HttpResponseChunk { .. }) {
                        saw_first_chunk = true;
                    }
                }
            }

            // 4. Emit CancelHttpRequest -> local engine TCP socket must close immediately!
            let cancel_cmd = GatewayToNodeFrame::CancelHttpRequest {
                stream_id: "stream-cancel-42".to_string(),
            };
            sink.send(Message::Text(
                serde_json::to_string(&cancel_cmd).unwrap().into(),
            ))
            .await
            .unwrap();

            tokio::time::timeout(Duration::from_secs(2), disconnected_rx)
                .await
                .expect(
                    "expected local engine HTTP stream to disconnect promptly on CancelHttpRequest",
                )
                .unwrap();

            // 5. Tunnel session remains healthy for StopEngine -> EngineStopped
            let stop_cmd = GatewayToNodeFrame::StopEngine {
                request_id: "req-stop".to_string(),
                worker_id: "wrk-cancel-test".to_string(),
            };
            sink.send(Message::Text(
                serde_json::to_string(&stop_cmd).unwrap().into(),
            ))
            .await
            .unwrap();

            let mut saw_stopped = false;
            while !saw_stopped {
                if let Some(Ok(Message::Text(txt))) = stream.next().await {
                    let frame: NodeToGatewayFrame = serde_json::from_str(&txt).unwrap();
                    if matches!(frame, NodeToGatewayFrame::EngineStopped { .. }) {
                        saw_stopped = true;
                    }
                }
            }

            let _ = sink.send(Message::Close(None)).await;
        });

        let cfg = StandbyTunnelConfig {
            gateway_url: format!("http://{ws_addr}"),
            cluster_token: None,
            node_id: "mac-cancel-node".to_string(),
            hostname: "mac-cancel-node.local".to_string(),
            vram_mb: 32768,
            peer_addr: None,
            rdma_device: None,
            connect_once: true,
        };
        run_standby_daemon(
            cfg,
            Arc::new(StaticUrlSpawner {
                base_url: format!("http://{engine_addr}"),
            }),
        )
        .await
        .unwrap();

        gw_task.await.unwrap();
        engine_srv.abort();
    }
}
