//! Lets the Control Plane and the engines lead the Gateway to another server, stay silent or answer
//! nonsense, and checks what the client, the log and the other server get to see.

use crate::{
    cloud_machine_tests::{Cloud, Log},
    coordinator::MachineTiming,
    standby_engine_tests::{PATIENCE, TestGateway, finished, serve},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderName, StatusCode, header::LOCATION},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{StreamExt, stream};
use serde_json::json;
use std::{
    convert::Infallible,
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, pause, resume, sleep},
};

fn redirect_to(address: &str) -> (StatusCode, [(HeaderName, String); 1]) {
    let status = StatusCode::TEMPORARY_REDIRECT;
    (status, [(LOCATION, address.to_string())])
}

/// Waits until the Gateway has logged this.
async fn logged(log: &Log, text: &str) {
    let deadline = Instant::now() + PATIENCE;
    while !log.text().contains(text) {
        assert!(Instant::now() < deadline, "no {text:?} in {}", log.text());
        sleep(Duration::from_millis(10)).await;
    }
}

/// A server that nobody has configured.
struct Elsewhere {
    url: String,
    /// An address there, with a part that belongs into no log
    address: String,
    requests: Arc<AtomicUsize>,
}

impl Elsewhere {
    async fn start() -> Self {
        let requests = Arc::<AtomicUsize>::default();
        let count = Arc::clone(&requests);
        let server = Router::new().fallback(async move || {
            count.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        });
        let url = format!("http://{}", serve(server).await);
        Self {
            address: format!("{url}/new?token=hidden"),
            url,
            requests,
        }
    }

    /// Checks that the log names this server, that the client doesn't get to know it, and that it has got
    /// no request.
    async fn was_only_named(&self, log: &Log, reply: &str) {
        logged(log, &format!("it leads to {}, which is not", self.url)).await;
        assert!(!log.text().contains("hidden"), "{}", log.text());
        assert!(!reply.contains(&self.url), "{reply}");
        assert_eq!(self.requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn no_call_to_the_control_plane_goes_on_to_another_server() {
    for (path, expected) in [
        ("/internal/verify-key", 502),
        ("/internal/deployments", 503),
        // The client doesn't notice that these two fail
        ("/internal/leases", 200),
        ("/internal/usage", 200),
    ] {
        let log = Log::of_this_test();
        let elsewhere = Elsewhere::start().await;
        let cloud = Cloud::start().await;
        cloud.listed(1).await;
        let address = elsewhere.address.clone();
        cloud.answer_at(path, move || redirect_to(&address));

        let reply = cloud.gateway.ask(false);
        if expected == 200 {
            let machine = cloud.machine(1).await;
            cloud.join(&machine).await.answer_request().await;
        }
        let (status, body) = finished(reply).await;
        assert_eq!(status, expected, "{path}: {body}");
        elsewhere.was_only_named(&log, &body).await;
    }
}

#[tokio::test]
async fn an_address_without_encryption_is_not_replaced_by_the_encrypted_one() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    let encrypted = "https://127.0.0.1:3001";
    cloud.answer_at("/internal/verify-key", || redirect_to(encrypted));
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 502, "{body}");
    assert!(log.text().contains(encrypted), "{}", log.text());
}

#[tokio::test]
async fn a_lease_is_sent_again_after_a_redirect_that_leads_nowhere() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    cloud.listed(1).await;
    cloud.answer_at("/internal/leases", || redirect_to("http://"));
    let _reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    logged(&log, "the answer has the status 307").await;
    cloud.set(|outside| outside.instead = None);
    cloud.lease(&machine, "").await;
}

#[tokio::test]
async fn an_answer_that_makes_no_sense_is_not_quoted() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    let nonsense = json!({ "provider": { "credentials": "the key of the provider" } });
    cloud.answer_at("/internal/deployments", move || Json(nonsense.clone()));
    let (status, body) = finished(cloud.gateway.ask(false)).await;
    assert_eq!(status, 503, "{body}");
    logged(&log, "Data error at line 1, column 52").await;
    for text in [body, log.text()] {
        assert!(!text.contains("the key"), "{text}");
    }
}

#[tokio::test]
async fn no_prompt_goes_on_to_another_server() {
    for stream in [false, true] {
        let log = Log::of_this_test();
        let elsewhere = Elsewhere::start().await;
        let address = elsewhere.address.clone();
        let engine = Router::new().fallback(async move || redirect_to(&address));
        let engine = format!("http://{}", serve(engine).await);

        let cloud = Cloud::start().await;
        let reply = cloud.gateway.ask(stream);
        let machine = cloud.machine(1).await;
        assert_eq!(cloud.register(&machine, &engine).await, StatusCode::OK);
        let (status, body) = finished(reply).await;
        // A streamed reply has begun before there is a worker
        assert_eq!(status, if stream { 200 } else { 502 }, "{body}");
        assert!(body.contains("error following redirect"), "{body}");
        elsewhere.was_only_named(&log, &body).await;
    }
}

/// The beginning of an answer whose end never comes.
fn without_an_end() -> Response {
    let beginning = stream::once(async { Ok::<_, Infallible>(Bytes::from(r#"{"valid":"#)) });
    Body::from_stream(beginning.chain(stream::pending())).into_response()
}

#[tokio::test]
async fn a_client_waits_thirty_seconds_for_a_silent_control_plane() {
    for begins in [false, true] {
        let (asked, mut arrived) = mpsc::unbounded_channel();
        let control_plane = Router::new().route(
            "/internal/verify-key",
            post(async move || {
                asked.send(()).unwrap();
                if begins {
                    without_an_end()
                } else {
                    pending().await
                }
            }),
        );
        let timing = MachineTiming::from_env();
        let gateway = TestGateway::with_control_plane(control_plane, timing).await;
        let reply = gateway.ask(false);
        arrived.recv().await.unwrap();

        // From now on the Gateway does nothing but wait, so the clock can jump ahead
        pause();
        sleep(Duration::from_secs(25)).await;
        assert!(!reply.is_finished(), "it has given up too early");
        sleep(Duration::from_secs(6)).await;
        resume();
        let (status, body) = finished(reply).await;
        assert_eq!(status, 502, "{body}");
    }
}

#[tokio::test]
async fn an_engine_may_take_longer_than_the_control_plane() {
    let (asked, mut arrived) = mpsc::unbounded_channel();
    let engine = Router::new().fallback(async move || {
        asked.send(()).unwrap();
        sleep(Duration::from_secs(120)).await;
        "{}"
    });
    let engine = format!("http://{}", serve(engine).await);
    let cloud = Cloud::start().await;
    let reply = cloud.gateway.ask(false);
    let machine = cloud.machine(1).await;
    assert_eq!(cloud.register(&machine, &engine).await, StatusCode::OK);
    arrived.recv().await.unwrap();
    pause();
    sleep(Duration::from_secs(121)).await;
    resume();
    let (status, body) = finished(reply).await;
    assert_eq!((status, body.as_str()), (200, "{}"));
}
