use crate::{build_s3_credentials_override, engine::build_engine_backend, s3_sync};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    GatewayToNodeFrame, NodeRegistrationRequest, NodeToGatewayFrame, WorkerBootstrapPayload,
};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use std::{path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    process::Child,
    sync::mpsc,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async,
    tungstenite::{client::IntoClientRequest, protocol::Message},
};
use tracing::{info, warn};

const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}
type BoxedStream = Pin<Box<dyn AsyncReadWrite>>;

pub struct SpawnedLocalEngine {
    pub base_url: String,
    pub child: Option<Child>,
}

impl SpawnedLocalEngine {
    pub async fn stop(&mut self) {
        if let Some(ref mut child) = self.child {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.child = None;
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
        let runtime_s3_creds = build_s3_credentials_override(bootstrap);
        let weights_path = s3_sync::ensure_weights_from_s3(
            &bootstrap.s3_uri,
            bootstrap.s3_endpoint_url.clone(),
            bootstrap.s3_region.clone(),
            runtime_s3_creds.as_ref(),
            &self.cache_dir,
        )
        .await?;

        let backend = build_engine_backend(&bootstrap.engine);
        let running = backend
            .start(&bootstrap.model_id, &weights_path, &bootstrap.engine_config)
            .await?;

        Ok(SpawnedLocalEngine {
            base_url: running.base_url,
            child: Some(running.child),
        })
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
        {
            if let Ok(pem_bytes) = std::fs::read(&ca_path) {
                for cert in CertificateDer::pem_slice_iter(&pem_bytes).flatten() {
                    let _ = roots.add(cert);
                }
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

async fn forward_http_request_to_local_engine(
    http: reqwest::Client,
    local_base_url: String,
    out_tx: mpsc::UnboundedSender<NodeToGatewayFrame>,
    stream_id: String,
    path: String,
    headers: Vec<(String, String)>,
    body_b64: String,
) {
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

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                stream_id,
                error: Some(format!("local engine request failed: {err}")),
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

    if out_tx
        .send(NodeToGatewayFrame::HttpResponseHead {
            stream_id: stream_id.clone(),
            status,
            content_type,
        })
        .is_err()
    {
        return;
    }

    let mut byte_stream = resp.bytes_stream();
    while let Some(chunk_res) = byte_stream.next().await {
        match chunk_res {
            Ok(chunk) => {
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
            Err(err) => {
                let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                    stream_id,
                    error: Some(format!("local engine stream read error: {err}")),
                });
                return;
            }
        }
    }

    let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
        stream_id,
        error: None,
    });
}

async fn wait_for_shutdown_signal() {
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

pub struct StandbyTunnelConfig {
    pub gateway_url: String,
    pub cluster_token: Option<String>,
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    pub connect_once: bool,
}

pub async fn run_standby_daemon(
    cfg: StandbyTunnelConfig,
    spawner: Arc<dyn LocalEngineSpawner>,
) -> Result<()> {
    let ws_url = normalize_tunnel_ws_url(&cfg.gateway_url);
    let mut backoff_sec = 1u64;

    loop {
        info!(
            ws_url = %ws_url,
            node_id = %cfg.node_id,
            vram_mb = cfg.vram_mb,
            "connecting standby GPU node to Gateway reverse WebSocket tunnel"
        );

        let res = run_single_standby_session(&ws_url, &cfg, Arc::clone(&spawner)).await;
        if let Ok(StandbyExit::Shutdown) = res {
            return Ok(());
        }
        if cfg.connect_once {
            return res.map(|_| ());
        }

        if let Err(err) = res {
            warn!(error = %err, backoff_sec = backoff_sec, "standby tunnel disconnected; reconnecting");
        } else {
            info!(backoff_sec = backoff_sec, "standby tunnel closed; reconnecting");
        }

        tokio::select! {
            _ = wait_for_shutdown_signal() => {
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
) -> Result<StandbyExit> {
    let mut req = ws_url
        .into_client_request()
        .context("failed building WebSocket upgrade request")?;
    if let Some(ref tok) = cfg.cluster_token {
        if !tok.trim().is_empty() {
            req.headers_mut().insert(
                "x-cluster-token",
                http::HeaderValue::from_str(tok.trim())?,
            );
        }
    }

    let io_stream = open_transport_stream(ws_url).await?;
    let (ws_stream, _) = client_async(req, io_stream)
        .await
        .context("WebSocket upgrade handshake failed")?;
    let (mut sink, mut stream) = ws_stream.split();

    let hello = serde_json::to_string(&NodeToGatewayFrame::StandbyHello {
        node_id: cfg.node_id.clone(),
        hostname: cfg.hostname.clone(),
        vram_mb: cfg.vram_mb,
    })?;
    sink.send(Message::Text(hello.into())).await?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NodeToGatewayFrame>();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;
    let mut active_engine: Option<(String, SpawnedLocalEngine)> = None;

    let mut ping_tick = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    ping_tick.tick().await;

    let result: Result<StandbyExit> = loop {
        tokio::select! {
            _ = wait_for_shutdown_signal() => {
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
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        let Ok(frame) = serde_json::from_str::<GatewayToNodeFrame>(&txt) else {
                            continue;
                        };
                        match frame {
                            GatewayToNodeFrame::SpawnEngine { request_id, worker_id, bootstrap } => {
                                if let Some((_, mut prev)) = active_engine.take() {
                                    prev.stop().await;
                                }
                                let model_id = bootstrap.model_id.clone();
                                match spawner.spawn_engine(&bootstrap).await {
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
                                            message: err.to_string(),
                                        });
                                    }
                                }
                            }
                            GatewayToNodeFrame::StopEngine { request_id, worker_id } => {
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
                                    tokio::spawn(forward_http_request_to_local_engine(
                                        http.clone(),
                                        eng.base_url.clone(),
                                        out_tx.clone(),
                                        stream_id,
                                        path,
                                        headers,
                                        body_b64,
                                    ));
                                } else {
                                    let _ = out_tx.send(NodeToGatewayFrame::HttpResponseEnd {
                                        stream_id,
                                        error: Some("standby node has no active local inference engine".to_string()),
                                    });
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
) -> Result<()> {
    let ws_url = normalize_tunnel_ws_url(gateway_url);
    let mut req = ws_url.as_str().into_client_request()?;
    if let Some(tok) = cluster_token {
        if !tok.trim().is_empty() {
            req.headers_mut().insert(
                "x-cluster-token",
                http::HeaderValue::from_str(tok.trim())?,
            );
        }
    }

    let io_stream = open_transport_stream(&ws_url).await?;
    let (ws_stream, _) = client_async(req, io_stream).await?;
    let (mut sink, mut stream) = ws_stream.split();

    let hello = serde_json::to_string(&NodeToGatewayFrame::EphemeralHello { registration })?;
    sink.send(Message::Text(hello.into())).await?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<NodeToGatewayFrame>();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;
    let mut ping_tick = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    ping_tick.tick().await;

    loop {
        tokio::select! {
            _ = wait_for_shutdown_signal() => {
                let _ = sink.send(Message::Close(None)).await;
                break;
            }
            _ = ping_tick.tick() => {
                if sink.send(Message::Ping(b"wrk-ping".to_vec().into())).await.is_err() {
                    break;
                }
            }
            Some(frame) = out_rx.recv() => {
                if let Ok(txt) = serde_json::to_string(&frame) {
                    if sink.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(GatewayToNodeFrame::HttpRequest { stream_id, path, headers, body_b64 }) = serde_json::from_str(&txt) {
                            tokio::spawn(forward_http_request_to_local_engine(
                                http.clone(),
                                engine.base_url.clone(),
                                out_tx.clone(),
                                stream_id,
                                path,
                                headers,
                                body_b64,
                            ));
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

    engine.stop().await;
    Ok(())
}
