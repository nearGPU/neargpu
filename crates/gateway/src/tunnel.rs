use crate::coordinator::ScaleToZeroCoordinator;
use anyhow::{Result, anyhow};
use axum::{
    extract::{
        State,
        ws::{CloseCode, CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::{
    SinkExt, StreamExt,
    future::join_all,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use neargpu_protocol::{
    GangBootstrapConfig, GangPeerSpec, GangTransport, GatewayToNodeFrame, NodeToGatewayFrame,
    ProviderRecord, WorkerBootstrapPayload,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};
use uuid::Uuid;

const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// How long the gateway waits for a worker to confirm the end of its connection.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Tells a cloud worker that nobody needs it any more, so that it ends instead of coming back.
pub const REFUSED: CloseCode = close_code::POLICY;

/// Tells a cloud worker to come back later, because the gateway doesn't know yet whether it needs it.
pub const NOT_YET: CloseCode = close_code::AGAIN;

/// What open replies say when a connection has ended without a better reason.
const DISCONNECTED: &str = "worker tunnel disconnected";

/// How long a gang start goes on listening after its first failure. One rank that fails can break the
/// others within milliseconds, and the error lists all of them in the order they came.
const GANG_FAILURE_WINDOW: Duration = Duration::from_millis(500);

fn env_timeout_ms(var_name: &str, default_secs: u64) -> u64 {
    let secs = std::env::var(var_name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_secs);
    secs.saturating_mul(1000)
}

struct TunnelStreamDropGuard {
    session: Arc<TunnelSession>,
    stream_id: String,
    armed: bool,
}

impl Drop for TunnelStreamDropGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self
            .session
            .pending_streams
            .remove(&self.stream_id)
            .is_some()
        {
            let _ = self
                .session
                .send_frame(GatewayToNodeFrame::CancelHttpRequest {
                    stream_id: self.stream_id.clone(),
                });
        }
    }
}

pub struct CancellableTunnelBodyStream {
    inner: ReceiverStream<Result<Bytes, io::Error>>,
    _guard: TunnelStreamDropGuard,
}

impl futures_util::Stream for CancellableTunnelBodyStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// The status, content type and `Server` header of a reply.
type ReplyHead = (u16, String, Option<String>);

struct PendingHttpStream {
    head_tx: Option<oneshot::Sender<Result<ReplyHead, String>>>,
    body_tx: mpsc::Sender<Result<Bytes, io::Error>>,
}

impl PendingHttpStream {
    /// Ends the reply with an error, instead of its head if that has not arrived yet.
    async fn fail(self, reason: String) {
        if let Some(head_tx) = self.head_tx {
            let _ = head_tx.send(Err(reason));
        } else {
            let _ = self.body_tx.send(Err(io::Error::other(reason))).await;
        }
    }
}

/// Why a session has come to its end.
enum SessionEnd {
    /// The connection is broken, or the worker has closed it without a word. It may come back.
    Lost(String),
    /// A cloud worker has said that it ends, and why.
    Exited(String),
    /// The gateway ends the connection.
    Closed(CloseCode),
}

pub struct TunnelSession {
    tx: mpsc::UnboundedSender<GatewayToNodeFrame>,
    /// The code with which the gateway wants to end the connection, once it does
    closing: watch::Sender<Option<CloseCode>>,
    pending_control: DashMap<String, oneshot::Sender<Result<(), String>>>,
    pending_streams: DashMap<String, PendingHttpStream>,
}

impl TunnelSession {
    fn new(tx: mpsc::UnboundedSender<GatewayToNodeFrame>) -> Arc<Self> {
        Arc::new(Self {
            tx,
            closing: watch::Sender::new(None),
            pending_control: DashMap::new(),
            pending_streams: DashMap::new(),
        })
    }

    fn send_frame(&self, frame: GatewayToNodeFrame) -> Result<()> {
        self.tx
            .send(frame)
            .map_err(|_| anyhow!("worker WebSocket tunnel closed"))
    }

    /// Ends the connection, even if the worker takes nothing any more.
    fn close(&self, code: CloseCode) {
        self.closing.send_replace(Some(code));
    }

    async fn until_closed(&self) -> CloseCode {
        let mut closing = self.closing.subscribe();
        loop {
            if let Some(code) = *closing.borrow_and_update() {
                return code;
            }
            let _ = closing.changed().await;
        }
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
                server,
            } => {
                if let Some(mut entry) = self.pending_streams.get_mut(&stream_id)
                    && let Some(head_tx) = entry.head_tx.take()
                {
                    let _ = head_tx.send(Ok((status, content_type, server)));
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
                    stream.fail(err_msg).await;
                }
            }
            // The session itself takes care of these
            NodeToGatewayFrame::StandbyHello { .. }
            | NodeToGatewayFrame::EphemeralHello { .. }
            | NodeToGatewayFrame::EngineExited { .. } => {}
        }
    }

    fn fail_control(&self, reason: &str) {
        let request_ids: Vec<String> = self
            .pending_control
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for request_id in request_ids {
            if let Some((_, waiter)) = self.pending_control.remove(&request_id) {
                let _ = waiter.send(Err(reason.to_string()));
            }
        }
    }

    async fn fail_streams(&self, reason: &str) {
        let stream_ids: Vec<String> = self
            .pending_streams
            .iter()
            .map(|e| e.key().clone())
            .collect();
        // Side by side, because a client that reads slowly holds up its own reply
        join_all(
            stream_ids
                .iter()
                .filter_map(|id| self.pending_streams.remove(id))
                .map(|(_, stream)| stream.fail(reason.to_string())),
        )
        .await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedGangTransport {
    Auto,
    Jaccl,
    Ring,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GangEndpointSpec {
    pub node_ids: Vec<String>,
    pub transport: RequestedGangTransport,
}

pub fn parse_gang_endpoint(raw_url: &str) -> Result<GangEndpointSpec> {
    let without_scheme = raw_url
        .strip_prefix("gang://")
        .ok_or_else(|| anyhow!("expected gang:// scheme"))?;
    if without_scheme.is_empty() || without_scheme.contains('#') {
        return Err(anyhow!("invalid gang:// endpointUrl '{raw_url}'"));
    }

    let (raw_members, raw_query) = match without_scheme.split_once('?') {
        Some((m, q)) => (m.trim_end_matches('/'), Some(q)),
        None => (without_scheme.trim_end_matches('/'), None),
    };

    if raw_members.is_empty() || raw_members.contains('/') {
        return Err(anyhow!(
            "gang:// endpointUrl must list comma-separated node IDs"
        ));
    }

    let mut node_ids = Vec::new();
    let mut seen = HashSet::new();
    for part in raw_members.split(',') {
        if part.is_empty() || part.trim() != part || part.chars().any(char::is_whitespace) {
            return Err(anyhow!(
                "invalid member node ID '{part}' in gang:// endpointUrl"
            ));
        }
        if !seen.insert(part.to_string()) {
            return Err(anyhow!(
                "duplicate member node ID '{part}' in gang:// endpointUrl"
            ));
        }
        node_ids.push(part.to_string());
    }
    if node_ids.len() < 2 {
        return Err(anyhow!(
            "gang:// endpointUrl requires at least 2 distinct member node IDs"
        ));
    }

    let mut transport = RequestedGangTransport::Auto;
    if let Some(q) = raw_query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| anyhow!("malformed query parameter '{pair}' in gang:// URL"))?;
            if k != "transport" {
                return Err(anyhow!(
                    "unsupported query parameter '{k}' in gang:// endpointUrl"
                ));
            }
            transport = match v {
                "auto" => RequestedGangTransport::Auto,
                "jaccl" => RequestedGangTransport::Jaccl,
                "ring" => RequestedGangTransport::Ring,
                other => {
                    return Err(anyhow!(
                        "unsupported gang:// transport '{other}'; expected auto, jaccl, or ring"
                    ));
                }
            };
        }
    }

    Ok(GangEndpointSpec {
        node_ids,
        transport,
    })
}

fn derive_gang_base_port(worker_id: &str) -> u16 {
    let mut hasher = Sha256::new();
    hasher.update(worker_id.as_bytes());
    let digest = hasher.finalize();
    let offset = u16::from_le_bytes([digest[0], digest[1]]) % 18_000;
    32_000 + offset
}

fn resolve_peer_host_and_port(raw_peer: &str, base_port: u16, rank: u32) -> (String, u16) {
    let trimmed = raw_peer.trim();
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && (!host.contains(':') || (host.starts_with('[') && host.ends_with(']')))
        && let Ok(port) = port_str.parse::<u16>()
        && port > 0
    {
        return (host.to_string(), port);
    }
    (trimmed.to_string(), base_port.saturating_add(rank as u16))
}

pub struct StandbyNodeRecord {
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    pub peer_addr: Option<String>,
    pub rdma_device: Option<String>,
    pub active_worker_id: Mutex<Option<String>>,
    pub session: Arc<TunnelSession>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StandbyNodeSnapshot {
    pub node_id: String,
    pub hostname: String,
    pub vram_mb: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdma_device: Option<String>,
    pub rdma_capable: bool,
    pub busy: bool,
    pub active_worker_id: Option<String>,
}

pub struct TunnelRegistry {
    standby_nodes: DashMap<String, Arc<StandbyNodeRecord>>,
    worker_sessions: DashMap<String, Arc<TunnelSession>>,
    standby_members_by_worker: DashMap<String, Vec<String>>,
    /// Gangs that are starting. Each one wants to hear when a member that was ready stops again, as the
    /// node's ID and the reason.
    starting_gangs: DashMap<String, mpsc::UnboundedSender<(String, String)>>,
    claim_lock: Mutex<()>,
    standby_spawn_timeout_ms: AtomicU64,
    engine_stop_timeout_ms: AtomicU64,
    upstream_header_timeout_ms: AtomicU64,
}

impl Default for TunnelRegistry {
    fn default() -> Self {
        Self {
            standby_nodes: DashMap::new(),
            worker_sessions: DashMap::new(),
            standby_members_by_worker: DashMap::new(),
            starting_gangs: DashMap::new(),
            claim_lock: Mutex::new(()),
            standby_spawn_timeout_ms: AtomicU64::new(env_timeout_ms(
                "STANDBY_SPAWN_TIMEOUT_SEC",
                300,
            )),
            engine_stop_timeout_ms: AtomicU64::new(env_timeout_ms("ENGINE_STOP_TIMEOUT_SEC", 20)),
            upstream_header_timeout_ms: AtomicU64::new(env_timeout_ms(
                "UPSTREAM_HEADER_TIMEOUT_SEC",
                600,
            )),
        }
    }
}

impl TunnelRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn standby_spawn_timeout(&self) -> Duration {
        Duration::from_millis(self.standby_spawn_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn engine_stop_timeout(&self) -> Duration {
        Duration::from_millis(self.engine_stop_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn upstream_header_timeout(&self) -> Duration {
        Duration::from_millis(self.upstream_header_timeout_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn set_standby_spawn_timeout_ms(&self, millis: u64) {
        self.standby_spawn_timeout_ms
            .store(millis.max(1), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn set_upstream_header_timeout_ms(&self, millis: u64) {
        self.upstream_header_timeout_ms
            .store(millis.max(1), Ordering::Relaxed);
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
                peer_addr: rec.peer_addr.clone(),
                rdma_device: rec.rdma_device.clone(),
                rdma_capable: rec.rdma_device.is_some(),
                busy: active.is_some(),
                active_worker_id: active,
            });
        }
        out
    }

    async fn claim_and_spawn_gang(
        &self,
        raw_gang_url: &str,
        vram_required_mb: u32,
        bootstrap: WorkerBootstrapPayload,
    ) -> Result<Option<(String, String)>> {
        let spec = parse_gang_endpoint(raw_gang_url)?;

        let (stopped_tx, mut stopped) = mpsc::unbounded_channel();
        let (members, worker_id, negotiated_transport) = {
            let _claim_guard = self.claim_lock.lock().await;

            let mut resolved = Vec::with_capacity(spec.node_ids.len());
            for id in &spec.node_ids {
                let Some(node) = self.standby_nodes.get(id).map(|e| e.value().clone()) else {
                    return Ok(None);
                };
                if node.peer_addr.is_none() {
                    return Ok(None);
                }
                resolved.push(node);
            }

            let combined_vram: u64 = resolved.iter().map(|n| u64::from(n.vram_mb)).sum();
            if combined_vram < u64::from(vram_required_mb) {
                return Ok(None);
            }

            let all_rdma = resolved.iter().all(|n| n.rdma_device.is_some());
            let transport = match spec.transport {
                RequestedGangTransport::Jaccl => {
                    if !all_rdma {
                        return Ok(None);
                    }
                    GangTransport::Jaccl
                }
                RequestedGangTransport::Ring => GangTransport::Ring,
                RequestedGangTransport::Auto => {
                    if all_rdma {
                        GangTransport::Jaccl
                    } else {
                        GangTransport::Ring
                    }
                }
            };

            for node in &resolved {
                if node.active_worker_id.lock().await.is_some() {
                    return Ok(None);
                }
            }

            let worker_id = format!("wrk-gang-{}", Uuid::new_v4());
            for node in &resolved {
                *node.active_worker_id.lock().await = Some(worker_id.clone());
            }
            self.standby_members_by_worker
                .insert(worker_id.clone(), spec.node_ids.clone());
            self.worker_sessions
                .insert(worker_id.clone(), Arc::clone(&resolved[0].session));
            self.starting_gangs.insert(worker_id.clone(), stopped_tx);

            (resolved, worker_id, transport)
        };

        let base_port = derive_gang_base_port(&worker_id);
        let mut peers = Vec::with_capacity(members.len());
        for (idx, node) in members.iter().enumerate() {
            let rank = idx as u32;
            let raw_peer = node.peer_addr.as_deref().unwrap_or("127.0.0.1");
            let (host, port) = resolve_peer_host_and_port(raw_peer, base_port, rank);
            peers.push(GangPeerSpec {
                rank,
                node_id: node.node_id.clone(),
                peer_addr: host,
                collective_port: port,
                vram_mb: node.vram_mb,
                rdma_device: node.rdma_device.clone(),
            });
        }
        let coordinator_addr = format!("{}:{}", peers[0].peer_addr, peers[0].collective_port);
        let world_size = members.len() as u32;

        let mut waiters = Vec::with_capacity(members.len());
        for (idx, node) in members.iter().enumerate() {
            let rank = idx as u32;
            let request_id = Uuid::new_v4().to_string();
            let (tx, rx) = oneshot::channel();
            node.session.pending_control.insert(request_id.clone(), tx);

            let mut rank_bootstrap = bootstrap.clone();
            rank_bootstrap.gang = Some(GangBootstrapConfig {
                gang_id: worker_id.clone(),
                world_size,
                rank,
                transport: negotiated_transport,
                coordinator_addr: coordinator_addr.clone(),
                peers: peers.clone(),
            });

            if node
                .session
                .send_frame(GatewayToNodeFrame::SpawnEngine {
                    request_id: request_id.clone(),
                    worker_id: worker_id.clone(),
                    bootstrap: Box::new(rank_bootstrap),
                })
                .is_err()
            {
                // The wait below then ends at once for this member
                node.session.pending_control.remove(&request_id);
            }
            waiters.push((node, request_id, rx));
        }

        let mut deadline = tokio::time::Instant::now() + self.standby_spawn_timeout();
        let mut starting: Vec<&str> = members.iter().map(|n| n.node_id.as_str()).collect();
        let mut failed: Vec<(String, String)> = Vec::new();
        let mut answers: FuturesUnordered<_> = waiters
            .iter_mut()
            .map(|(node, _, rx)| async { (node.node_id.as_str(), rx.await) })
            .collect();
        loop {
            let (node_id, reason) = tokio::select! {
                answer = answers.next() => {
                    let Some((node_id, answer)) = answer else { break };
                    starting.retain(|id| *id != node_id);
                    match answer {
                        Ok(Ok(())) => continue,
                        Ok(Err(reason)) => (node_id.to_string(), reason),
                        Err(_) => (node_id.to_string(), "tunnel disconnected".to_string()),
                    }
                }
                Some(stop) = stopped.recv() => stop,
                () = tokio::time::sleep_until(deadline) => break,
            };
            if failed.is_empty() {
                deadline = deadline.min(tokio::time::Instant::now() + GANG_FAILURE_WINDOW);
            }
            failed.push((node_id, reason));
        }
        drop(answers);
        // From here on, an engine that stops retires the worker. Before, it could still end up here.
        self.starting_gangs.remove(&worker_id);
        while let Some(stop) = stopped.recv().await {
            failed.push(stop);
        }

        // A member that reports an error and then goes away has failed once
        let mut seen = HashSet::new();
        let mut failures: Vec<String> = failed
            .iter()
            .filter(|(node_id, _)| seen.insert(node_id))
            .map(|(node_id, reason)| {
                format!("gang member '{node_id}' failed booting engine: {reason}")
            })
            .collect();
        if !starting.is_empty() {
            let late = format!("'{}'", starting.join("', '"));
            failures.push(if failures.is_empty() {
                format!("timed out waiting for gang member {late} engine readiness")
            } else {
                format!("still starting: {late}")
            });
        }
        if !failures.is_empty() {
            for (node, request_id, _) in &waiters {
                node.session.pending_control.remove(request_id);
            }
            let _ = self.stop_standby_worker(&worker_id).await;
            return Err(anyhow!("{}", failures.join("; ")));
        }
        Ok(Some((spec.node_ids.join(","), worker_id)))
    }

    pub async fn claim_and_spawn_standby(
        &self,
        candidate_provider: &ProviderRecord,
        vram_required_mb: u32,
        bootstrap: WorkerBootstrapPayload,
    ) -> Result<Option<(String, String)>> {
        if let Some(raw_url) = candidate_provider.endpoint_url.as_deref()
            && raw_url.starts_with("gang://")
        {
            return self
                .claim_and_spawn_gang(raw_url, vram_required_mb, bootstrap)
                .await;
        }

        let explicit_node_id = candidate_provider
            .endpoint_url
            .as_deref()
            .and_then(|u| u.strip_prefix("node://"))
            .map(|s| s.trim_end_matches('/').trim())
            .filter(|s| !s.is_empty());

        let chosen = {
            let _claim_guard = self.claim_lock.lock().await;
            let candidates: Vec<Arc<StandbyNodeRecord>> = self
                .standby_nodes
                .iter()
                .map(|e| e.value().clone())
                .collect();

            let mut selected: Option<(Arc<StandbyNodeRecord>, String)> = None;

            if let Some(required_id) = explicit_node_id {
                for node in candidates {
                    if node.node_id != required_id || node.vram_mb < vram_required_mb {
                        continue;
                    }
                    let mut active = node.active_worker_id.lock().await;
                    if active.is_none() {
                        let worker_id = format!("wrk-standby-{}", Uuid::new_v4());
                        *active = Some(worker_id.clone());
                        selected = Some((Arc::clone(&node), worker_id));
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
                        selected = Some((Arc::clone(node), worker_id));
                        break;
                    }
                }

                // Pass 2: fall back to any other idle standby node in the pool with sufficient VRAM.
                if selected.is_none() {
                    for node in candidates {
                        if node.node_id == candidate_provider.id || node.vram_mb < vram_required_mb
                        {
                            continue;
                        }
                        let mut active = node.active_worker_id.lock().await;
                        if active.is_none() {
                            let worker_id = format!("wrk-standby-{}", Uuid::new_v4());
                            *active = Some(worker_id.clone());
                            selected = Some((Arc::clone(&node), worker_id));
                            break;
                        }
                    }
                }
            }

            if let Some((ref node, ref worker_id)) = selected {
                self.standby_members_by_worker
                    .insert(worker_id.clone(), vec![node.node_id.clone()]);
                self.worker_sessions
                    .insert(worker_id.clone(), Arc::clone(&node.session));
            }
            selected
        };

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
            let _ = self.stop_standby_worker(&worker_id).await;
            return Err(err);
        }

        let failure = match tokio::time::timeout(self.standby_spawn_timeout(), rx).await {
            Ok(Ok(Ok(()))) => return Ok(Some((node.node_id.clone(), worker_id))),
            Ok(Ok(Err(engine_err))) => format!(
                "standby node '{}' failed booting engine: {engine_err}",
                node.node_id
            ),
            Ok(Err(_)) | Err(_) => {
                node.session.pending_control.remove(&request_id);
                format!(
                    "timed out waiting for standby node '{}' engine readiness",
                    node.node_id
                )
            }
        };
        // Without this, an engine that is still loading would keep its memory with nobody using it
        let _ = self.stop_standby_worker(&worker_id).await;
        Err(anyhow!(failure))
    }

    /// Lets requests reach a worker through its own connection to the gateway. Ends the connection that
    /// it had before.
    pub fn open_worker_tunnel(&self, worker_id: &str, session: &Arc<TunnelSession>) {
        let before = self
            .worker_sessions
            .insert(worker_id.to_string(), Arc::clone(session));
        if let Some(before) = before {
            before.close(REFUSED);
        }
    }

    /// Sends no more requests through a connection. Returns `false` if it has not been the one that
    /// requests take.
    pub fn close_worker_tunnel(&self, worker_id: &str, session: &Arc<TunnelSession>) -> bool {
        self.worker_sessions
            .remove_if(worker_id, |_, current| Arc::ptr_eq(current, session))
            .is_some()
    }

    /// Ends the connection of a cloud worker that nobody needs any more, and the worker with it.
    pub fn refuse_worker(&self, worker_id: &str) {
        if let Some((_, session)) = self.worker_sessions.remove(worker_id) {
            session.close(REFUSED);
        }
    }

    /// Whether a worker on standby nodes is still in use. It ends when one of its engines stops.
    pub fn has_standby_worker(&self, worker_id: &str) -> bool {
        self.standby_members_by_worker.contains_key(worker_id)
    }

    pub async fn stop_standby_worker(&self, worker_id: &str) -> Result<()> {
        self.worker_sessions.remove(worker_id);
        if let Some((_, member_ids)) = self.standby_members_by_worker.remove(worker_id) {
            self.stop_engines(worker_id, member_ids).await;
        }
        Ok(())
    }

    async fn stop_engines(&self, worker_id: &str, member_ids: Vec<String>) {
        let stop_timeout = self.engine_stop_timeout();
        let mut stop_futs = Vec::with_capacity(member_ids.len());
        for node_id in member_ids {
            let Some(node) = self.standby_nodes.get(&node_id).map(|e| e.value().clone()) else {
                continue;
            };
            // A node that has connected anew runs nothing, or already another worker
            if node.active_worker_id.lock().await.as_deref() != Some(worker_id) {
                continue;
            }
            let wrk_owned = worker_id.to_string();
            stop_futs.push(async move {
                let request_id = Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                node.session.pending_control.insert(request_id.clone(), tx);

                if node
                    .session
                    .send_frame(GatewayToNodeFrame::StopEngine {
                        request_id: request_id.clone(),
                        worker_id: wrk_owned.clone(),
                    })
                    .is_ok()
                {
                    let _ = tokio::time::timeout(stop_timeout, rx).await;
                } else {
                    node.session.pending_control.remove(&request_id);
                }

                let mut active = node.active_worker_id.lock().await;
                if active.as_deref() == Some(wrk_owned.as_str()) {
                    *active = None;
                }
            });
        }

        join_all(stop_futs).await;
    }

    pub async fn proxy_http(
        &self,
        worker_id: &str,
        path: &str,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> Result<(u16, String, Option<String>, CancellableTunnelBodyStream)> {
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
        let mut drop_guard = TunnelStreamDropGuard {
            session: Arc::clone(&session),
            stream_id: stream_id.clone(),
            armed: true,
        };

        let body_b64 = BASE64.encode(&body);
        if let Err(err) = session.send_frame(GatewayToNodeFrame::HttpRequest {
            stream_id: stream_id.clone(),
            path: path.to_string(),
            headers,
            body_b64,
        }) {
            drop_guard.armed = false;
            session.pending_streams.remove(&stream_id);
            return Err(err);
        }

        let header_timeout = self.upstream_header_timeout();
        let (status, content_type, server) = tokio::time::timeout(header_timeout, head_rx)
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out waiting {:.1}s for tunnel HTTP response headers",
                    header_timeout.as_secs_f64()
                )
            })?
            .map_err(|_| anyhow!("tunnel closed before sending HTTP response headers"))?
            .map_err(|reason| anyhow!(reason))?;

        Ok((
            status,
            content_type,
            server,
            CancellableTunnelBodyStream {
                inner: ReceiverStream::new(body_rx),
                _guard: drop_guard,
            },
        ))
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

/// Takes a worker out of service because the engine or the tunnel of one of its nodes has gone.
///
/// Open replies fail last, when the other engines have stopped, so that a client that tries again finds
/// the nodes free.
async fn retire_standby_worker(
    coord: &ScaleToZeroCoordinator,
    worker_id: &str,
    node_id: &str,
    reason: &str,
) {
    let tunnels = &coord.tunnels;
    if let Some(start) = tunnels.starting_gangs.get(worker_id) {
        let _ = start.send((node_id.to_string(), reason.to_string()));
        return;
    }
    // Only the first report counts. A start that is just coming to its end notices that this is gone.
    let Some((_, member_ids)) = tunnels.standby_members_by_worker.remove(worker_id) else {
        return;
    };
    let head = tunnels.worker_sessions.remove(worker_id);
    let reason = format!("standby node '{node_id}' failed: {reason}");
    warn!(worker_id = %worker_id, "{reason}");
    coord.evict_worker_by_id(worker_id).await;
    tunnels.stop_engines(worker_id, member_ids).await;
    if let Some((_, head)) = head {
        head.fail_streams(&reason).await;
    }
}

/// Sends a worker its frames, and a ping from time to time, for as long as its connection takes them. The
/// first ping goes out at once. It tells a cloud worker that it was taken in.
async fn send_frames(
    sink: &mut SplitSink<WebSocket, Message>,
    frames: &mut mpsc::UnboundedReceiver<GatewayToNodeFrame>,
) {
    let mut pings = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    loop {
        let message = tokio::select! {
            _ = pings.tick() => Message::Ping(Bytes::from_static(b"gw-ping")),
            Some(frame) = frames.recv() => match serde_json::to_string(&frame) {
                Ok(text) => Message::Text(text.into()),
                Err(_) => continue,
            },
        };
        if sink.send(message).await.is_err() {
            return;
        }
    }
}

/// Waits for the next text from a worker. Without any message for as long as `silence`, the connection
/// counts as broken.
async fn next_text(
    stream: &mut SplitStream<WebSocket>,
    silence: Option<Duration>,
) -> Result<Utf8Bytes, String> {
    loop {
        let message = match silence {
            Some(silence) => tokio::time::timeout(silence, stream.next())
                .await
                .map_err(|_| format!("the worker has sent nothing for {silence:?}"))?,
            None => stream.next().await,
        };
        match message {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(DISCONNECTED.to_string()),
            // The library answers pings by itself
            Some(Ok(_)) => {}
        }
    }
}

/// Ends a connection and says why.
async fn close_socket(
    mut sink: SplitSink<WebSocket, Message>,
    mut stream: SplitStream<WebSocket>,
    code: CloseCode,
) {
    let goodbye = async {
        let reason = Utf8Bytes::default();
        let frame = CloseFrame { code, reason };
        if sink.send(Message::Close(Some(frame))).await.is_ok() {
            // The code can get lost if the connection is dropped before the worker has answered
            while let Some(Ok(_)) = stream.next().await {}
        }
    };
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, goodbye).await;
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

    let mut registered_standby_record: Option<Arc<StandbyNodeRecord>> = None;
    let mut registered_ephemeral_worker_id: Option<String> = None;

    match hello_frame {
        NodeToGatewayFrame::StandbyHello {
            node_id,
            hostname,
            vram_mb,
            peer_addr,
            rdma_device,
        } => {
            let normalized_peer = peer_addr
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let normalized_rdma = rdma_device
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            info!(
                node_id = %node_id,
                hostname = %hostname,
                vram_mb = vram_mb,
                peer_addr = ?normalized_peer,
                rdma_device = ?normalized_rdma,
                "standby GPU node connected via outbound WebSocket tunnel"
            );
            let record = Arc::new(StandbyNodeRecord {
                node_id: node_id.clone(),
                hostname,
                vram_mb,
                peer_addr: normalized_peer,
                rdma_device: normalized_rdma,
                active_worker_id: Mutex::new(None),
                session: Arc::clone(&session),
            });
            coord
                .tunnels
                .standby_nodes
                .insert(node_id, Arc::clone(&record));
            registered_standby_record = Some(record);
        }
        NodeToGatewayFrame::EphemeralHello { registration } => {
            let worker_id = match coord.register_tunnel(&registration, &session).await {
                Ok(worker_id) => worker_id,
                Err(code) => {
                    close_socket(ws_sink, ws_stream, code).await;
                    return;
                }
            };
            info!(worker_id = %worker_id, "ephemeral tunnel worker registered READY");
            registered_ephemeral_worker_id = Some(worker_id);
        }
        _ => {
            warn!("unexpected initial frame on /internal/tunnel");
            return;
        }
    }

    let silence = registered_ephemeral_worker_id
        .is_some()
        .then(|| coord.longest_silence());
    let receive = async {
        loop {
            let text = match next_text(&mut ws_stream, silence).await {
                Ok(text) => text,
                Err(reason) => break SessionEnd::Lost(reason),
            };
            match serde_json::from_str::<NodeToGatewayFrame>(&text) {
                Ok(NodeToGatewayFrame::EngineExited { worker_id, message }) => {
                    let Some(node) = &registered_standby_record else {
                        break SessionEnd::Exited(message);
                    };
                    let (coord, node_id) = (Arc::clone(&coord), node.node_id.clone());
                    // Not here, because the answer to `StopEngine` comes through this session
                    tokio::spawn(async move {
                        retire_standby_worker(&coord, &worker_id, &node_id, &message).await;
                    });
                }
                Ok(frame) => session.handle_incoming_frame(frame).await,
                Err(_) => {}
            }
        }
    };
    // Side by side, because a worker that takes nothing any more must not hold up the rest
    let end = tokio::select! {
        end = receive => end,
        () = send_frames(&mut ws_sink, &mut out_rx) => SessionEnd::Lost(DISCONNECTED.to_string()),
        code = session.until_closed() => SessionEnd::Closed(code),
    };

    // From here on nothing can be sent, so a request that still comes this way fails at once
    drop(out_rx);
    session.fail_control("tunnel disconnected");

    if let Some(rec) = registered_standby_record {
        let node_id = rec.node_id.clone();
        coord
            .tunnels
            .standby_nodes
            .remove_if(&node_id, |_, current| Arc::ptr_eq(current, &rec));

        info!(node_id = %node_id, "standby GPU node WebSocket tunnel disconnected");
        let active_worker_id = rec.active_worker_id.lock().await.take();
        if let Some(active_wrk) = active_worker_id {
            retire_standby_worker(&coord, &active_wrk, &node_id, "tunnel disconnected").await;
        }
    }

    let (reason, code, may_return) = match end {
        SessionEnd::Lost(reason) => (reason, None, true),
        SessionEnd::Exited(reason) => (reason, Some(REFUSED), false),
        SessionEnd::Closed(code) => (DISCONNECTED.to_string(), Some(code), false),
    };
    if let Some(wrk_id) = registered_ephemeral_worker_id {
        info!(worker_id = %wrk_id, reason = %reason, "ephemeral tunnel worker disconnected");
        coord.tunnel_ended(&wrk_id, &session, may_return).await;
    }
    let goodbye = async {
        if let Some(code) = code {
            close_socket(ws_sink, ws_stream, code).await;
        }
    };
    tokio::join!(goodbye, session.fail_streams(&reason));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gang_endpoint_accepts_valid_member_lists_and_transports() {
        let auto_spec = parse_gang_endpoint("gang://mac-studio-0,mac-studio-1").unwrap();
        assert_eq!(auto_spec.node_ids, vec!["mac-studio-0", "mac-studio-1"]);
        assert_eq!(auto_spec.transport, RequestedGangTransport::Auto);

        let jaccl_spec = parse_gang_endpoint("gang://mac-0,mac-1,mac-2/?transport=jaccl").unwrap();
        assert_eq!(jaccl_spec.node_ids, vec!["mac-0", "mac-1", "mac-2"]);
        assert_eq!(jaccl_spec.transport, RequestedGangTransport::Jaccl);

        let ring_spec = parse_gang_endpoint("gang://tb-a,tb-b?transport=ring").unwrap();
        assert_eq!(ring_spec.node_ids, vec!["tb-a", "tb-b"]);
        assert_eq!(ring_spec.transport, RequestedGangTransport::Ring);
    }

    #[test]
    fn parse_gang_endpoint_rejects_invalid_member_lists_and_query_params() {
        assert!(parse_gang_endpoint("node://mac-0").is_err());
        assert!(parse_gang_endpoint("gang://mac-only-one").is_err());
        assert!(parse_gang_endpoint("gang://mac-0,mac-0").is_err());
        assert!(parse_gang_endpoint("gang://mac-0,").is_err());
        assert!(parse_gang_endpoint("gang://mac-0,mac-1?transport=nccl").is_err());
        assert!(parse_gang_endpoint("gang://mac-0,mac-1?foo=bar").is_err());
    }

    #[test]
    fn resolve_peer_host_and_port_assigns_per_rank_offsets_unless_explicit() {
        assert_eq!(
            resolve_peer_host_and_port("169.254.10.1", 34_100, 0),
            ("169.254.10.1".to_string(), 34_100)
        );
        assert_eq!(
            resolve_peer_host_and_port("127.0.0.1", 34_100, 1),
            ("127.0.0.1".to_string(), 34_101)
        );
        assert_eq!(
            resolve_peer_host_and_port("169.254.10.2:41005", 34_100, 1),
            ("169.254.10.2".to_string(), 41_005)
        );
    }
}
