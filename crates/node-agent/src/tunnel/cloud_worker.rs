//! The connection of a cloud worker to the Gateway.
//!
//! The worker opens it itself, so its machine needs no open port. On some providers the machine ends
//! together with its worker, so the worker has to end as soon as nobody needs it any more.

use super::{
    ActiveStreamMap, BoxedStream, ENGINE_EXIT_WAIT, SpawnedLocalEngine, TunnelHttpForwardParams,
    WS_KEEPALIVE_INTERVAL, abort_all_tracked_streams, cancel_tracked_stream,
    normalize_tunnel_ws_url, open_tunnel, resolve_upstream_header_timeout,
    resolve_upstream_stream_idle_timeout, spawn_tracked_http_forward,
};
use anyhow::Result;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use neargpu_protocol::{GatewayToNodeFrame, NodeRegistrationRequest, NodeToGatewayFrame};
use std::{
    pin::{Pin, pin},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, Result as WebSocketResult, protocol::frame::coding::CloseCode},
};
use tracing::{info, warn};

type Sink = SplitSink<WebSocketStream<BoxedStream>, Message>;
type Stream = SplitStream<WebSocketStream<BoxedStream>>;
type Frames = mpsc::UnboundedReceiver<NodeToGatewayFrame>;

/// How long a cloud worker waits for the Gateway. Tests wait less.
#[derive(Clone, Copy)]
struct Timing {
    /// For one attempt to connect
    connect: Duration,
    /// For a sign of life, before the connection counts as broken
    silence: Duration,
    /// For the Gateway to read why the worker ends
    report: Duration,
    /// Before the next attempt to connect. Doubles with each failure, up to `longest_pause`.
    first_pause: Duration,
    longest_pause: Duration,
}

impl Timing {
    fn pause_after(&self, pause: Duration) -> Duration {
        (pause * 2).min(self.longest_pause)
    }
}

const TIMING: Timing = Timing {
    connect: Duration::from_secs(15),
    silence: Duration::from_secs(60),
    report: Duration::from_secs(5),
    first_pause: Duration::from_secs(1),
    longest_pause: Duration::from_secs(15),
};

/// What a worker does after its connection has ended, and why.
enum Next {
    End(String),
    TryAgain(String),
}

struct CloudWorker {
    ws_url: String,
    cluster_token: Option<String>,
    registration: NodeRegistrationRequest,
    engine_url: String,
    http: reqwest::Client,
    /// How long the worker stays without a connection
    idle_timeout: Duration,
    timing: Timing,
}

/// Answers the Gateway's requests with an engine until nobody needs the worker any more, and stops the
/// engine then.
///
/// A worker that loses its connection keeps the model loaded and tries to come back. It gives up when
/// the Gateway refuses it, and after `idle_timeout` without a connection, because the Gateway would have
/// deleted its idle machine by then.
pub async fn run_ephemeral_worker_tunnel(
    gateway_url: &str,
    cluster_token: Option<&str>,
    registration: NodeRegistrationRequest,
    idle_timeout: Duration,
    mut engine: SpawnedLocalEngine,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let worker = CloudWorker {
        ws_url: normalize_tunnel_ws_url(gateway_url),
        cluster_token: cluster_token.map(str::to_string),
        registration,
        engine_url: engine.base_url.clone(),
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()?,
        idle_timeout,
        timing: TIMING,
    };
    let ending = async {
        tokio::select! {
            () = shutdown => "the worker was asked to stop".to_string(),
            message = engine.exited() => message,
        }
    };
    let reason = worker.stay_connected(ending).await;
    info!(worker_id = %worker.registration.worker_id, reason = %reason, "the cloud worker ends");
    engine.stop().await;
    Ok(())
}

impl CloudWorker {
    /// Keeps the worker connected until it has to end, and returns the reason. `ending` completes when
    /// the reason lies in the worker itself.
    async fn stay_connected(&self, ending: impl Future<Output = String>) -> String {
        let mut ending = pin!(ending);
        let mut unconnected_since = Instant::now();
        let mut pause = self.timing.first_pause;
        loop {
            let mut connected = false;
            let next = self.connect_once(ending.as_mut(), &mut connected).await;
            if connected {
                unconnected_since = Instant::now();
                pause = self.timing.first_pause;
            }
            let problem = match next {
                Next::End(reason) => return reason,
                Next::TryAgain(problem) => problem,
            };
            let left = self
                .idle_timeout
                .saturating_sub(unconnected_since.elapsed());
            if left.is_zero() {
                return format!(
                    "no connection to the Gateway for {:?} ({problem})",
                    self.idle_timeout
                );
            }
            warn!(
                worker_id = %self.registration.worker_id,
                error = %problem,
                retry_in = ?pause.min(left),
                "the cloud worker has no connection to the Gateway"
            );
            tokio::select! {
                biased;
                reason = &mut ending => return reason,
                () = sleep(pause.min(left)) => {}
            }
            pause = self.timing.pause_after(pause);
        }
    }

    /// Opens a connection and answers requests for as long as it holds. Sets `connected` once the
    /// Gateway has taken the worker in.
    async fn connect_once(
        &self,
        mut ending: Pin<&mut impl Future<Output = String>>,
        connected: &mut bool,
    ) -> Next {
        let opening = open_tunnel(&self.ws_url, self.cluster_token.as_deref());
        let tunnel = tokio::select! {
            biased;
            reason = &mut ending => return Next::End(reason),
            opened = timeout(self.timing.connect, opening) => match opened {
                Ok(Ok(tunnel)) => tunnel,
                Ok(Err(err)) => return Next::TryAgain(format!("{err:#}")),
                Err(_) => return Next::TryAgain("the Gateway has not answered".to_string()),
            },
        };
        let (mut sink, mut stream) = tunnel.split();
        let (out, mut frames) = mpsc::unbounded_channel();
        let _ = out.send(NodeToGatewayFrame::EphemeralHello {
            registration: self.registration.clone(),
        });
        let replies = ActiveStreamMap::default();
        // Side by side, because a Gateway that takes nothing any more must not hold up the rest
        let next = tokio::select! {
            biased;
            reason = &mut ending => {
                let report = self.report(&reason, &mut sink, &mut stream, &mut frames);
                if !matches!(timeout(self.timing.report, report).await, Ok(Ok(()))) {
                    warn!("the Gateway may not have heard why the cloud worker ends");
                }
                Next::End(reason)
            }
            next = self.answer(&mut stream, &out, &replies, connected) => next,
            problem = send_frames(&mut sink, &mut frames) => Next::TryAgain(problem),
        };
        abort_all_tracked_streams(&replies);
        next
    }

    /// Passes requests on to the engine until the connection has ended or gone silent.
    async fn answer(
        &self,
        stream: &mut Stream,
        out: &mpsc::UnboundedSender<NodeToGatewayFrame>,
        replies: &ActiveStreamMap,
        connected: &mut bool,
    ) -> Next {
        let silence = self.timing.silence;
        loop {
            let message = match timeout(silence, stream.next()).await {
                Ok(Some(Ok(message))) => message,
                Ok(Some(Err(err))) => {
                    return Next::TryAgain(format!("the connection is broken: {err}"));
                }
                Ok(None) => return Next::TryAgain("the connection has ended".to_string()),
                Err(_) => {
                    return Next::TryAgain(format!("the Gateway has sent nothing for {silence:?}"));
                }
            };
            if let Message::Close(frame) = message {
                return match frame.map_or(CloseCode::Status, |frame| frame.code) {
                    CloseCode::Policy => {
                        Next::End("the Gateway does not need the worker any more".to_string())
                    }
                    code => Next::TryAgain(format!("the Gateway has closed with code {code}")),
                };
            }
            // The Gateway sends a ping as soon as it has taken a worker in
            if !*connected {
                *connected = true;
                info!(worker_id = %self.registration.worker_id, "the cloud worker is connected");
            }
            // The library answers pings by itself
            let Message::Text(text) = message else {
                continue;
            };
            match serde_json::from_str(&text) {
                Ok(GatewayToNodeFrame::HttpRequest {
                    stream_id,
                    path,
                    headers,
                    body_b64,
                }) => spawn_tracked_http_forward(
                    replies,
                    self.http.clone(),
                    self.engine_url.clone(),
                    out.clone(),
                    TunnelHttpForwardParams {
                        stream_id,
                        path,
                        headers,
                        body_b64,
                        header_timeout: resolve_upstream_header_timeout(),
                        stream_idle_timeout: resolve_upstream_stream_idle_timeout(),
                        engine_exit_wait: ENGINE_EXIT_WAIT,
                    },
                ),
                Ok(GatewayToNodeFrame::CancelHttpRequest { stream_id })
                    if cancel_tracked_stream(replies, &stream_id) =>
                {
                    info!(
                        stream_id = %stream_id,
                        "aborted in-flight ephemeral tunnel HTTP stream on client disconnect"
                    );
                }
                _ => {}
            }
        }
    }

    /// Tells the Gateway why the worker ends, after everything that is still waiting to be sent.
    async fn report(
        &self,
        reason: &str,
        sink: &mut Sink,
        stream: &mut Stream,
        frames: &mut Frames,
    ) -> WebSocketResult<()> {
        frames.close();
        while let Some(frame) = frames.recv().await {
            sink.send(text_of(&frame)).await?;
        }
        let report = NodeToGatewayFrame::EngineExited {
            worker_id: self.registration.worker_id.clone(),
            message: reason.to_string(),
        };
        sink.send(text_of(&report)).await?;
        sink.send(Message::Close(None)).await?;
        // The report can get lost if the worker is gone before the Gateway has read it
        while let Some(Ok(_)) = stream.next().await {}
        Ok(())
    }
}

fn text_of(frame: &NodeToGatewayFrame) -> Message {
    let text = serde_json::to_string(frame).expect("a frame has only fields that JSON knows");
    Message::Text(text.into())
}

/// Sends the worker's frames, and a ping from time to time, until the connection takes no more. Returns
/// the problem.
async fn send_frames(sink: &mut Sink, frames: &mut Frames) -> String {
    let mut pings = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    pings.tick().await;
    loop {
        let message = tokio::select! {
            _ = pings.tick() => Message::Ping("wrk-ping".into()),
            Some(frame) = frames.recv() => text_of(&frame),
        };
        if let Err(err) = sink.send(message).await {
            return format!("the connection takes nothing any more: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::tests::drain_http_request;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use std::future::pending;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
        task::JoinHandle,
    };
    use tokio_tungstenite::{accept_async, tungstenite::protocol::CloseFrame};

    const PATIENCE: Duration = Duration::from_secs(20);

    type Tunnel = WebSocketStream<TcpStream>;

    struct Gateway(TcpListener);

    impl Gateway {
        async fn start() -> Self {
            Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
        }

        /// A worker for this Gateway that waits less than a real one.
        fn worker(&self) -> CloudWorker {
            CloudWorker {
                ws_url: normalize_tunnel_ws_url(&self.0.local_addr().unwrap().to_string()),
                cluster_token: None,
                registration: NodeRegistrationRequest {
                    worker_id: "worker-1".to_string(),
                    provider_instance_id: "pod-1".to_string(),
                    deployment_id: "dep-1".to_string(),
                    model_id: "model-1".to_string(),
                    inference_base_url: "tunnel://worker-1".to_string(),
                    join_token: "token-1".to_string(),
                },
                engine_url: "http://127.0.0.1:1".to_string(),
                http: reqwest::Client::new(),
                idle_timeout: Duration::from_secs(600),
                timing: Timing {
                    connect: Duration::from_secs(1),
                    silence: Duration::from_secs(1),
                    report: PATIENCE,
                    first_pause: Duration::from_millis(10),
                    longest_pause: Duration::from_millis(50),
                },
            }
        }

        /// Waits until a worker tries to connect.
        async fn attempt(&self) -> TcpStream {
            let attempt = timeout(PATIENCE, self.0.accept()).await;
            attempt.expect("no worker has tried to connect").unwrap().0
        }

        /// Accepts the next connection, and expects the token of the machine as its first message.
        async fn accept(&self) -> Tunnel {
            let mut tunnel = accept_async(self.attempt().await).await.unwrap();
            match next_frame(&mut tunnel).await {
                NodeToGatewayFrame::EphemeralHello { registration } => {
                    assert_eq!(registration.join_token, "token-1");
                }
                other => panic!("expected a hello, got {other:?}"),
            }
            tunnel
        }

        /// Accepts the next connection and shows the worker that it is welcome.
        async fn take_in(&self) -> Tunnel {
            let mut tunnel = self.accept().await;
            tunnel.send(Message::Ping("".into())).await.unwrap();
            assert!(tunnel.next().await.unwrap().unwrap().is_pong());
            tunnel
        }

        async fn turn_away(&self, code: CloseCode) {
            let reason = "".into();
            let mut tunnel = self.accept().await;
            tunnel
                .close(Some(CloseFrame { code, reason }))
                .await
                .unwrap();
        }
    }

    async fn next_frame(tunnel: &mut Tunnel) -> NodeToGatewayFrame {
        loop {
            let message = timeout(PATIENCE, tunnel.next()).await;
            let message = message.expect("the worker says nothing").unwrap().unwrap();
            if let Message::Text(text) = message {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// Waits for the worker to pass a request on, and reads it.
    async fn next_request(engine: &TcpListener) -> TcpStream {
        let request = timeout(PATIENCE, engine.accept()).await;
        let (mut request, _) = request.expect("the engine gets no request").unwrap();
        drain_http_request(&mut request).await;
        request
    }

    /// Runs a worker until it ends, and returns the reason.
    fn run(
        worker: CloudWorker,
        ending: impl Future<Output = String> + Send + 'static,
    ) -> JoinHandle<String> {
        tokio::spawn(async move { worker.stay_connected(ending).await })
    }

    async fn end_of(worker: JoinHandle<String>) -> String {
        let end = timeout(PATIENCE, worker).await;
        end.expect("the worker is still running").unwrap()
    }

    /// More than fits into the buffers of a connection
    fn long_reply() -> Vec<u8> {
        (0..16 << 20).map(|n| (n >> 10) as u8).collect()
    }

    /// Starts an engine that gives one long reply. The handle ends when the worker has read all of it.
    async fn engine_with_long_reply() -> (String, JoinHandle<()>) {
        let engine = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", engine.local_addr().unwrap());
        let served = tokio::spawn(async move {
            let (mut socket, _) = engine.accept().await.unwrap();
            drain_http_request(&mut socket).await;
            let body = long_reply();
            let length = body.len();
            let head =
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n");
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            let _ = socket.read_u8().await;
        });
        (url, served)
    }

    async fn send(tunnel: &mut Tunnel, frame: GatewayToNodeFrame) {
        let text = serde_json::to_string(&frame).unwrap();
        tunnel.send(Message::Text(text.into())).await.unwrap();
    }

    fn request() -> GatewayToNodeFrame {
        GatewayToNodeFrame::HttpRequest {
            stream_id: "reply".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![],
            body_b64: BASE64.encode("{}"),
        }
    }

    #[tokio::test]
    async fn a_worker_leaves_a_gateway_that_has_gone_silent() {
        let gateway = Gateway::start().await;
        let _worker = run(gateway.worker(), pending());
        let mut silent = gateway.take_in().await;
        gateway.accept().await;
        assert!(!matches!(silent.next().await, Some(Ok(_))));
    }

    #[tokio::test]
    async fn a_worker_leaves_a_gateway_that_has_stopped_reading() {
        let (engine_url, _served) = engine_with_long_reply().await;
        let gateway = Gateway::start().await;
        let worker = CloudWorker {
            engine_url,
            ..gateway.worker()
        };
        let _worker = run(worker, pending());
        let mut stuck = gateway.take_in().await;
        send(&mut stuck, request()).await;
        gateway.accept().await;
    }

    #[tokio::test]
    async fn a_ping_or_an_answer_to_one_is_enough_to_keep_a_connection() {
        let quiet_connection = async |sign_of_life: Message| {
            let gateway = Gateway::start().await;
            let mut worker = gateway.worker();
            worker.timing.silence = Duration::from_secs(2);
            let worker = run(worker, pending());
            let mut tunnel = gateway.accept().await;
            for _ in 0..25 {
                tunnel.send(sign_of_life.clone()).await.unwrap();
                sleep(Duration::from_millis(100)).await;
            }
            let another = timeout(Duration::from_millis(100), gateway.0.accept()).await;
            assert!(another.is_err(), "the worker has opened another connection");
            assert!(!worker.is_finished());
        };
        // A proxy that answers pings itself lets only the answers through
        tokio::join!(
            quiet_connection(Message::Ping("".into())),
            quiet_connection(Message::Pong("".into())),
        );
    }

    #[tokio::test]
    async fn a_worker_tries_again_whatever_keeps_it_from_connecting() {
        let gateway = Gateway::start().await;
        let worker = run(gateway.worker(), pending());
        // The Gateway hangs up, does not answer at all, or is missing behind its proxy
        drop(gateway.attempt().await);
        let _unanswered = gateway.attempt().await;
        let mut proxy = gateway.attempt().await;
        let answer = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
        proxy.write_all(answer).await.unwrap();
        // It does not know its machines yet, stops, or has a problem
        for code in [CloseCode::Again, CloseCode::Away, CloseCode::Error] {
            gateway.turn_away(code).await;
        }
        gateway.take_in().await;
        assert!(!worker.is_finished());
    }

    #[tokio::test]
    async fn a_worker_that_is_never_taken_in_ends_after_its_idle_timeout() {
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.idle_timeout = Duration::from_secs(2);
        worker.timing.first_pause = PATIENCE * 2;
        let worker = run(worker, pending());
        // The second attempt comes at the last moment, long before the pause would be over
        gateway.turn_away(CloseCode::Again).await;
        gateway.turn_away(CloseCode::Again).await;
        assert_eq!(
            end_of(worker).await,
            "no connection to the Gateway for 2s (the Gateway has closed with code 1013)"
        );
    }

    #[tokio::test]
    async fn the_idle_timeout_begins_with_the_loss_of_the_connection() {
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.idle_timeout = worker.timing.silence / 2;
        let _worker = run(worker, pending());
        let _silent = gateway.take_in().await;
        gateway.accept().await;
    }

    #[test]
    fn the_pauses_grow_to_fifteen_seconds() {
        let pauses = std::iter::successors(Some(TIMING.first_pause), |&pause| {
            Some(TIMING.pause_after(pause))
        });
        let seconds: Vec<u64> = pauses.take(6).map(|pause| pause.as_secs()).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 15, 15]);
    }

    #[tokio::test]
    async fn the_pauses_start_over_after_a_connection() {
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.timing.first_pause = Duration::from_millis(100);
        worker.timing.longest_pause = PATIENCE;
        let _worker = run(worker, pending());
        // Pauses of 100, 200, 400 and 800 milliseconds
        for _ in 0..4 {
            drop(gateway.attempt().await);
        }
        let tunnel = gateway.take_in().await;
        let lost = Instant::now();
        drop(tunnel);
        gateway.attempt().await;
        assert!(lost.elapsed() < Duration::from_millis(1600));
    }

    #[tokio::test]
    async fn the_engine_is_free_again_when_nobody_waits_for_its_reply() {
        let engine = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.engine_url = format!("http://{}", engine.local_addr().unwrap());
        // Otherwise the worker would give up the connection, and the reply with it
        worker.timing.silence = PATIENCE * 2;
        let _worker = run(worker, pending());
        let mut tunnel = gateway.take_in().await;
        for is_cancelled in [true, false] {
            send(&mut tunnel, request()).await;
            let mut reply = next_request(&engine).await;
            if is_cancelled {
                let stream_id = "reply".to_string();
                send(
                    &mut tunnel,
                    GatewayToNodeFrame::CancelHttpRequest { stream_id },
                )
                .await;
            } else {
                tunnel.get_mut().shutdown().await.unwrap();
            }
            let end = timeout(PATIENCE, reply.read_u8()).await;
            assert!(end.expect("the engine still works on the reply").is_err());
        }
    }

    #[tokio::test]
    async fn a_worker_ends_at_once_while_it_has_no_connection() {
        for is_paused in [false, true] {
            let gateway = Gateway::start().await;
            let mut worker = gateway.worker();
            worker.timing.connect = PATIENCE * 2;
            worker.timing.first_pause = PATIENCE * 2;
            let (end, ending) = oneshot::channel();
            let worker = run(worker, async { ending.await.unwrap() });
            let attempt = gateway.attempt().await;
            if is_paused {
                drop(attempt);
                sleep(Duration::from_millis(200)).await;
            }
            end.send("the engine stopped".to_string()).unwrap();
            assert_eq!(end_of(worker).await, "the engine stopped");
        }
    }

    #[tokio::test]
    async fn a_reply_that_breaks_off_waits_for_the_reason_of_the_workers_end() {
        let engine = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.engine_url = format!("http://{}", engine.local_addr().unwrap());
        worker.timing.silence = PATIENCE;
        let (end, ending) = oneshot::channel();
        let _worker = run(worker, async { ending.await.unwrap() });
        let mut tunnel = gateway.take_in().await;
        send(&mut tunnel, request()).await;
        let reply = next_request(&engine).await;
        // The connections of an engine that crashes close a moment before its process has ended
        drop((engine, reply));
        sleep(Duration::from_millis(200)).await;
        end.send("the engine crashed".to_string()).unwrap();
        let first = next_frame(&mut tunnel).await;
        let is_reason = matches!(first, NodeToGatewayFrame::EngineExited { .. });
        assert!(is_reason, "{first:?}");
    }

    #[tokio::test]
    async fn a_worker_sends_complete_replies_before_it_reports_its_end() {
        let (engine_url, served) = engine_with_long_reply().await;
        let gateway = Gateway::start().await;
        let mut worker = gateway.worker();
        worker.engine_url = engine_url;
        worker.timing.silence = PATIENCE;
        let (end, ending) = oneshot::channel();
        let worker = run(worker, async { ending.await.unwrap() });
        let mut tunnel = gateway.take_in().await;
        send(&mut tunnel, request()).await;
        // The worker has the whole reply, but most of it does not fit into the connection
        timeout(PATIENCE, served).await.unwrap().unwrap();
        sleep(Duration::from_millis(200)).await;
        end.send("the engine stopped".to_string()).unwrap();

        let mut reply = Vec::new();
        let mut is_complete = false;
        loop {
            match next_frame(&mut tunnel).await {
                NodeToGatewayFrame::HttpResponseHead { status, .. } => assert_eq!(status, 200),
                NodeToGatewayFrame::HttpResponseChunk { chunk_b64, .. } => {
                    reply.extend(BASE64.decode(chunk_b64).unwrap());
                }
                NodeToGatewayFrame::HttpResponseEnd { error: None, .. } => is_complete = true,
                NodeToGatewayFrame::EngineExited { worker_id, message } => {
                    assert_eq!((&*worker_id, &*message), ("worker-1", "the engine stopped"));
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(is_complete);
        assert!(reply == long_reply(), "the reply has a hole");
        // The worker stays until the Gateway has closed the connection
        sleep(Duration::from_millis(200)).await;
        assert!(!worker.is_finished());
        drop(tunnel);
        assert_eq!(end_of(worker).await, "the engine stopped");
    }
}
