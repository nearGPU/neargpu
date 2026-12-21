use crate::coordinator::ScaleToZeroCoordinator;
use anyhow::{Result, anyhow};
use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use neargpu_protocol::{
    GatewayToNodeFrame, NodeToGatewayFrame, ProviderRecord, WorkerBootstrapPayload,
};
use serde::Serialize;
use std::{io, sync::Arc, time::Duration};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};
use uuid::Uuid;

const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

struct PendingHttpStream {
    head_tx: Option<oneshot::Sender<(u16, String)>>,
    body_tx: mpsc::Sender<Result<Bytes, io::Error>>,
}

pub struct TunnelSession {
    tx: mpsc::UnboundedSender<GatewayToNodeFrame>,
    pending_control: DashMap<String, oneshot::Sender<Result<(), String>>>,
    pending_streams: DashMap<String, PendingHttpStream>,
}

impl TunnelSession {
    fn new(tx: mpsc::UnboundedSender<GatewayToNodeFrame>) -> Arc<Self> {
        Arc::new(Self {
            tx,
            pending_control: DashMap::new(),
            pending_streams: DashMap::new(),
        })
    }

    fn send_frame(&self, frame: GatewayToNodeFrame) -> Result<()> {
        self.tx
            .send(frame)
            .map_err(|_| anyhow!("worker WebSocket tunnel closed"))
    }

    async fn handle_incoming_frame(&self, frame: NodeToGatewayFrame) {
        match frame {
            NodeToGatewayFrame::EngineReady { request_id, .. }
            | NodeToGatewayFrame::EngineStopped { request_id, .. } => {
                if let Some((_, waiter)) = self.pending_control.remove(&request_id) {
                    let _ = waiter.send(Ok(()));
                }
            }
            NodeToGatewayFrame::EngineError {
                request_id,
                message,
            } => {
                if let Some((_, waiter)) = self.pending_control.remove(&request_id) {
                    let _ = waiter.send(Err(message));
                }
            }
            NodeToGatewayFrame::HttpResponseHead {
                stream_id,
                status,
                content_type,
            } => {
                if let Some(mut entry) = self.pending_streams.get_mut(&stream_id)
                    && let Some(head_tx) = entry.head_tx.take()
                {
                    let _ = head_tx.send((status, content_type));
                }
            }
            NodeToGatewayFrame::HttpResponseChunk {
                stream_id,
                chunk_b64,
            } => {
                let body_tx = self
                    .pending_streams
                    .get(&stream_id)
                    .map(|e| e.body_tx.clone());
                if let Some(tx) = body_tx {
                    match BASE64.decode(chunk_b64.as_bytes()) {
                        Ok(raw) => {
                            let _ = tx.send(Ok(Bytes::from(raw))).await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(Err(io::Error::new(io::ErrorKind::InvalidData, err)))
                                .await;
                        }
                    }
                }
            }
            NodeToGatewayFrame::HttpResponseEnd { stream_id, error } => {
                if let Some((_, stream)) = self.pending_streams.remove(&stream_id)
                    && let Some(err_msg) = error
                {
                    if let Some(head_tx) = stream.head_tx {
                        let _ = head_tx.send((502, "application/json".to_string()));
                    }
                    let _ = stream.body_tx.send(Err(io::Error::other(err_msg))).await;
                }
            }
            NodeToGatewayFrame::StandbyHello { .. } | NodeToGatewayFrame::EphemeralHello { .. } => {
            }
        }
    }

    async fn disconnect_all(&self) {
        let ctrl_keys: Vec<String> = self
            .pending_control
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for k in ctrl_keys {
            if let Some((_, tx)) = self.pending_control.remove(&k) {
                let _ = tx.send(Err("tunnel disconnected".to_string()));
            }
        }

        let stream_keys: Vec<String> = self
            .pending_streams
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for k in stream_keys {
            if let Some((_, stream)) = self.pending_streams.remove(&k) {
                let _ = stream
                    .body_tx
                    .send(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "worker tunnel disconnected",
                    )))
                    .await;
            }
        }
    }
}

pub struct StandbyNodeRecord {
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    pub active_worker_id: Mutex<Option<String>>,
    pub session: Arc<TunnelSession>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StandbyNodeSnapshot {
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    pub busy: bool,
    pub active_worker_id: Option<String>,
}

#[derive(Default)]
pub struct TunnelRegistry {
    standby_nodes: DashMap<String, Arc<StandbyNodeRecord>>,
    worker_sessions: DashMap<String, Arc<TunnelSession>>,
    standby_by_worker: DashMap<String, String>,
}

impl TunnelRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn standby_snapshot(&self) -> Vec<StandbyNodeSnapshot> {
        let records: Vec<Arc<StandbyNodeRecord>> = self
            .standby_nodes
            .iter()
            .map(|e| e.value().clone())
            .collect();
        let mut out = Vec::with_capacity(records.len());
        for rec in records {
            let active = rec.active_worker_id.lock().await.clone();
            out.push(StandbyNodeSnapshot {
                node_id: rec.node_id.clone(),
                hostname: rec.hostname.clone(),
                vram_mb: rec.vram_mb,
                busy: active.is_some(),
                active_worker_id: active,
            });
        }
        out
    }

    pub async fn claim_and_spawn_standby(
        &self,
        candidate_provider: &ProviderRecord,
        vram_required_mb: u32,
        bootstrap: WorkerBootstrapPayload,
    ) -> Result<Option<(String, String)>> {
        let explicit_node_id = candidate_provider
            .endpoint_url
            .as_deref()
            .and_then(|u| u.strip_prefix("node://"))
            .map(|s| s.trim_end_matches('/').trim())
            .filter(|s| !s.is_empty());

        let candidates: Vec<Arc<StandbyNodeRecord>> = self
            .standby_nodes
            .iter()
            .map(|e| e.value().clone())
            .collect();

        let mut chosen: Option<(Arc<StandbyNodeRecord>, String)> = None;

        if let Some(required_id) = explicit_node_id {
            for node in candidates {
                if node.node_id != required_id || node.vram_mb < vram_required_mb {
                    continue;
                }
                let mut active = node.active_worker_id.lock().await;
                if active.is_none() {
                    let worker_id = format!("wrk-standby-{}", Uuid::new_v4());
                    *active = Some(worker_id.clone());
                    chosen = Some((Arc::clone(&node), worker_id));
                    break;
                }
            }
        } else {
            // Pass 1: prefer an idle standby node whose `node_id` matches `candidate_provider.id`.
            for node in &candidates {
                if node.node_id != candidate_provider.id || node.vram_mb < vram_required_mb {
                    continue;
                }
                let mut active = node.active_worker_id.lock().await;
                if active.is_none() {
                    let worker_id = format!("wrk-standby-{}", Uuid::new_v4());
                    *active = Some(worker_id.clone());
                    chosen = Some((Arc::clone(node), worker_id));
                    break;
                }
            }

            // Pass 2: fall back to any other idle standby node in the pool with sufficient VRAM.
            if chosen.is_none() {
                for node in candidates {
                    if node.node_id == candidate_provider.id || node.vram_mb < vram_required_mb {
                        continue;
                    }
                    let mut active = node.active_worker_id.lock().await;
                    if active.is_none() {
                        let worker_id = format!("wrk-standby-{}", Uuid::new_v4());
                        *active = Some(worker_id.clone());
                        chosen = Some((Arc::clone(&node), worker_id));
                        break;
                    }
                }
            }
        }

        let Some((node, worker_id)) = chosen else {
            return Ok(None);
        };

        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        node.session.pending_control.insert(request_id.clone(), tx);

        if let Err(err) = node.session.send_frame(GatewayToNodeFrame::SpawnEngine {
            request_id: request_id.clone(),
            worker_id: worker_id.clone(),
            bootstrap: Box::new(bootstrap),
        }) {
            node.session.pending_control.remove(&request_id);
            *node.active_worker_id.lock().await = None;
            return Err(err);
        }

        let wait_res = tokio::time::timeout(Duration::from_secs(120), rx).await;
        match wait_res {
            Ok(Ok(Ok(()))) => {
                self.worker_sessions
                    .insert(worker_id.clone(), Arc::clone(&node.session));
                self.standby_by_worker
                    .insert(worker_id.clone(), node.node_id.clone());
                Ok(Some((node.node_id.clone(), worker_id)))
            }
            Ok(Ok(Err(engine_err))) => {
                *node.active_worker_id.lock().await = None;
                Err(anyhow!(
                    "standby node '{}' failed booting engine: {engine_err}",
                    node.node_id
                ))
            }
            Ok(Err(_)) | Err(_) => {
                node.session.pending_control.remove(&request_id);
                *node.active_worker_id.lock().await = None;
                Err(anyhow!(
                    "timed out waiting for standby node '{}' engine readiness",
                    node.node_id
                ))
            }
        }
    }

    pub async fn stop_standby_worker(&self, worker_id: &str) -> Result<()> {
        self.worker_sessions.remove(worker_id);
        let Some((_, node_id)) = self.standby_by_worker.remove(worker_id) else {
            return Ok(());
        };
        let Some(node) = self.standby_nodes.get(&node_id).map(|e| e.value().clone()) else {
            return Ok(());
        };

        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        node.session.pending_control.insert(request_id.clone(), tx);

        if node
            .session
            .send_frame(GatewayToNodeFrame::StopEngine {
                request_id: request_id.clone(),
                worker_id: worker_id.to_string(),
            })
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(10), rx).await;
        } else {
            node.session.pending_control.remove(&request_id);
        }

        let mut active = node.active_worker_id.lock().await;
        if active.as_deref() == Some(worker_id) {
            *active = None;
        }
        Ok(())
    }

    pub async fn proxy_http(
        &self,
        worker_id: &str,
        path: &str,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> Result<(u16, String, ReceiverStream<Result<Bytes, io::Error>>)> {
        let session = self
            .worker_sessions
            .get(worker_id)
            .map(|e| e.value().clone())
            .ok_or_else(|| anyhow!("no active WebSocket tunnel for worker '{worker_id}'"))?;

        let stream_id = Uuid::new_v4().to_string();
        let (head_tx, head_rx) = oneshot::channel();
        let (body_tx, body_rx) = mpsc::channel(64);
        session.pending_streams.insert(
            stream_id.clone(),
            PendingHttpStream {
                head_tx: Some(head_tx),
                body_tx,
            },
        );

        let body_b64 = BASE64.encode(&body);
        if let Err(err) = session.send_frame(GatewayToNodeFrame::HttpRequest {
            stream_id: stream_id.clone(),
            path: path.to_string(),
            headers,
            body_b64,
        }) {
            session.pending_streams.remove(&stream_id);
            return Err(err);
        }

        let (status, content_type) = tokio::time::timeout(Duration::from_secs(300), head_rx)
            .await
            .map_err(|_| anyhow!("timed out waiting for tunnel HTTP response headers"))?
            .map_err(|_| anyhow!("tunnel closed before sending HTTP response headers"))?;

        Ok((status, content_type, ReceiverStream::new(body_rx)))
    }
}

pub async fn handle_tunnel_ws_upgrade(
    State(coord): State<Arc<ScaleToZeroCoordinator>>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let provided_tok = headers
        .get("x-cluster-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    if !coord.verify_cluster_token(provided_tok) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    match ws {
        Ok(ws) => ws.on_upgrade(move |socket| run_gateway_ws_session(socket, coord)),
        Err(rejection) => rejection.into_response(),
    }
}

async fn run_gateway_ws_session(socket: WebSocket, coord: Arc<ScaleToZeroCoordinator>) {
    let (mut ws_sink, mut ws_stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<GatewayToNodeFrame>();
    let session = TunnelSession::new(out_tx);

    // Wait for initial Hello frame (`StandbyHello` or `EphemeralHello`)
    let hello_frame = loop {
        match tokio::time::timeout(Duration::from_secs(15), ws_stream.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                match serde_json::from_str::<NodeToGatewayFrame>(&txt) {
                    Ok(frame) => break frame,
                    Err(err) => {
                        warn!(error = %err, "invalid tunnel hello frame");
                        return;
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(p)))) => {
                if ws_sink.send(Message::Pong(p)).await.is_err() {
                    return;
                }
            }
            Ok(Some(Ok(Message::Pong(_)))) => continue,
            _ => return,
        }
    };

    let mut registered_standby_node_id: Option<String> = None;
    let mut registered_ephemeral_worker_id: Option<String> = None;

    match hello_frame {
        NodeToGatewayFrame::StandbyHello {
            node_id,
            hostname,
            vram_mb,
        } => {
            info!(
                node_id = %node_id,
                hostname = %hostname,
                vram_mb = vram_mb,
                "standby GPU node connected via outbound WebSocket tunnel"
            );
            let record = Arc::new(StandbyNodeRecord {
                node_id: node_id.clone(),
                hostname,
                vram_mb,
                active_worker_id: Mutex::new(None),
                session: Arc::clone(&session),
            });
            coord.tunnels.standby_nodes.insert(node_id.clone(), record);
            registered_standby_node_id = Some(node_id);
        }
        NodeToGatewayFrame::EphemeralHello { mut registration } => {
            let worker_id = registration.worker_id.clone();
            registration.inference_base_url = format!("tunnel://{worker_id}");
            coord
                .tunnels
                .worker_sessions
                .insert(worker_id.clone(), Arc::clone(&session));

            match coord.register_node(registration).await {
                Ok(true) => {
                    info!(worker_id = %worker_id, "ephemeral tunnel worker registered READY");
                    registered_ephemeral_worker_id = Some(worker_id);
                }
                _ => {
                    coord.tunnels.worker_sessions.remove(&worker_id);
                    let _ = ws_sink.send(Message::Close(None)).await;
                    return;
                }
            }
        }
        _ => {
            warn!("unexpected initial frame on /internal/tunnel");
            return;
        }
    }

    let mut ping_interval = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    ping_interval.tick().await;

    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if ws_sink.send(Message::Ping(Bytes::from_static(b"gw-ping"))).await.is_err() {
                    break;
                }
            }
            Some(frame) = out_rx.recv() => {
                if let Ok(json_text) = serde_json::to_string(&frame)
                    && ws_sink.send(Message::Text(json_text.into())).await.is_err() {
                        break;
                    }
            }
            msg_opt = ws_stream.next() => {
                match msg_opt {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(frame) = serde_json::from_str::<NodeToGatewayFrame>(&txt) {
                            session.handle_incoming_frame(frame).await;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    session.disconnect_all().await;

    if let Some(node_id) = registered_standby_node_id {
        if let Some((_, rec)) = coord.tunnels.standby_nodes.remove(&node_id)
            && let Some(active_wrk) = rec.active_worker_id.lock().await.take()
        {
            coord.tunnels.worker_sessions.remove(&active_wrk);
            coord.tunnels.standby_by_worker.remove(&active_wrk);
            coord.evict_worker_by_id(&active_wrk).await;
        }
        info!(node_id = %node_id, "standby GPU node WebSocket tunnel disconnected");
    }

    if let Some(wrk_id) = registered_ephemeral_worker_id {
        coord.tunnels.worker_sessions.remove(&wrk_id);
        coord.evict_worker_by_id(&wrk_id).await;
        info!(worker_id = %wrk_id, "ephemeral tunnel worker disconnected");
    }
}
