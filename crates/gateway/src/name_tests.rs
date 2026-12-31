//! Asks for names that resemble those of a model and its provider, and checks that the Gateway takes every
//! name literally and keeps nothing about those that do not exist.

use crate::{
    cloud_machine_tests::{Cloud, Log},
    standby_engine_tests::{KEY_FOR_ALL, finished},
};
use axum::http::{StatusCode, header::LOCATION};
use futures_util::{StreamExt, future::join_all, stream};
use reqwest::{Client, RequestBuilder};
use serde_json::json;
use std::time::Duration;
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};

const KEY_FOR_ONE: &str = "ngpu_sk_model_1";

/// None of these is `model-1`, although each has once led to it, or could do so on some way.
const OTHER_MODELS: [&str; 14] = [
    "model-1?1",
    "model-1#1",
    "x/../model-1",
    "./model-1",
    "/model-1",
    "model-1/",
    "model-1/.",
    "model%2D1",
    "mod\nel-1",
    "model-1\u{feff}",
    "\u{feff}model-1",
    "MODEL-1",
    ".",
    "..",
];

/// And none of these is `cloud`.
const OTHER_PROVIDERS: [&str; 9] = [
    "cloud\u{feff}",
    "\u{feff}cloud",
    "cloud?1",
    "cloud#1",
    "cloud&providerId=cloud",
    "cloud%20",
    "x/../cloud",
    "CLOUD",
    "..",
];

fn request(cloud: &Cloud, http: &Client, key: &str, model: &str, stream: bool) -> RequestBuilder {
    let address = cloud.gateway.address;
    http.post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({
            "model": model,
            "messages": [{ "role": "user", "content": "hello" }],
            "stream": stream,
        }))
}

/// Sends a request and returns the status and the whole reply.
async fn reply(request: RequestBuilder) -> (u16, String) {
    finished(tokio::spawn(async move {
        let reply = request.send().await.unwrap();
        (reply.status().as_u16(), reply.text().await.unwrap())
    }))
    .await
}

/// Sends a request that no worker can answer, and checks that the client hears why.
async fn expect_unknown(cloud: &Cloud, http: &Client, key: &str, model: &str, stream: bool) {
    let (status, body) = reply(request(cloud, http, key, model, stream)).await;
    // A streamed reply has begun by then
    let expected = if stream { 200 } else { 503 };
    assert_eq!(status, expected, "{model:?}: {body}");
    let known = body.contains("unknown or unconfigured model");
    assert!(known, "{model:?}: {body}");
}

#[tokio::test]
async fn another_spelling_is_another_name() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    for stream in [false, true] {
        for model in OTHER_MODELS {
            expect_unknown(&cloud, &http, KEY_FOR_ALL, model, stream).await;
        }
        for provider in OTHER_PROVIDERS {
            let name = format!("model-1@{provider}");
            for key in [KEY_FOR_ONE, KEY_FOR_ALL] {
                expect_unknown(&cloud, &http, key, &name, stream).await;
            }
        }
    }
    assert_eq!(cloud.orders(), [""; 0]);
    assert_eq!(cloud.gateway.coordinator.remembered_names().await, [""; 0]);
}

#[tokio::test]
async fn a_name_that_looks_like_a_path_leads_to_no_other_route() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    for name in [".", "..", "../../api/v1/usage", "50%2f \\ ü;a=b&c+d"] {
        expect_unknown(&cloud, &http, KEY_FOR_ALL, name, false).await;
    }
    let asked = [
        "/internal/deployments/..%2F..%2Fapi%2Fv1%2Fusage",
        "/internal/deployments/50%252f%20%5C%20%C3%BC%3Ba%3Db%26c%2Bd",
    ];
    assert_eq!(cloud.lookups(), asked);
}

#[tokio::test]
async fn a_model_with_a_slash_in_its_name_has_a_worker_of_its_own() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    let reply = tokio::spawn(reply(request(
        &cloud,
        &http,
        KEY_FOR_ALL,
        "org/model-1",
        false,
    )));
    let machine = cloud.machine(1).await;
    assert_eq!(machine.model_id, "org/model-1");
    let mut worker = cloud.join(&machine).await;
    worker.answer_request().await;
    assert_eq!(finished(reply).await.0, 200);
}

#[tokio::test]
async fn a_very_long_name_stays_out_of_the_log() {
    let log = Log::of_this_test();
    let cloud = Cloud::start().await;
    let name = "x".repeat(10_000);
    let (status, body) = reply(request(&cloud, &Client::new(), KEY_FOR_ALL, &name, false)).await;
    assert_eq!(status, 503, "{body}");
    cloud.answer_at("/internal/deployments", || {
        (StatusCode::FOUND, [(LOCATION, "http://127.0.0.1:1")])
    });
    let (status, body) = reply(request(&cloud, &Client::new(), KEY_FOR_ALL, &name, false)).await;
    assert_eq!(status, 503, "{body}");
    assert!(log.text().contains("it leads to"), "{}", log.text());
    assert!(!log.text().contains(&"x".repeat(201)), "{}", log.text());
}

#[tokio::test]
async fn an_answer_about_something_else_counts_as_none() {
    let cloud = Cloud::start().await;
    cloud.set(|outside| outside.mixes_names_up = true);
    let http = Client::new();
    for name in ["model-2", "model-2@cloud", "model-1@other"] {
        expect_unknown(&cloud, &http, KEY_FOR_ALL, name, false).await;
    }
    assert_eq!(cloud.orders(), [""; 0]);
}

#[tokio::test]
async fn the_header_can_name_any_provider() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    let ask = |provider: &[u8]| {
        let request = request(&cloud, &http, KEY_FOR_ONE, "model-1", false);
        reply(request.header("x-ngpu-provider", provider))
    };

    let (status, body) = ask("büro-mac".as_bytes()).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("on provider 'büro-mac'"), "{body}");
    let asked = "/internal/deployments/model-1?providerId=b%C3%BCro-mac";
    assert_eq!(cloud.lookups(), [asked]);

    // The same name in Latin-1
    let (status, body) = ask(b"b\xfcro-mac").await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("x-ngpu-provider"), "{body}");
    assert_eq!(cloud.lookups().len(), 1);
    assert_eq!(cloud.orders(), [""; 0]);
}

/// On several threads, because requests that end at the same time must not rely on each other to tidy up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_that_do_not_exist_leave_nothing_behind() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    let (_machine, mut worker) = cloud.warm_worker("model-1").await;
    let names = (0..1000).flat_map(|number| {
        let provider = (KEY_FOR_ONE, format!("model-1@nowhere-{number}"));
        [provider, (KEY_FOR_ALL, format!("nothing-{number}"))]
    });
    stream::iter(names.enumerate())
        .for_each_concurrent(50, async |(number, (key, name))| {
            expect_unknown(&cloud, &http, key, &name, number % 3 == 0).await;
        })
        .await;
    cloud.until_remembered(&["model-1"]).await;

    let answer = tokio::spawn(reply(request(&cloud, &http, KEY_FOR_ONE, "model-1", false)));
    worker.answer_request().await;
    assert_eq!(finished(answer).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_who_wait_for_a_name_that_does_not_exist_hear_why() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    for name in ["nothing", "model-1@nowhere"] {
        let (answer, wait) = oneshot::channel();
        cloud.set(|outside| outside.deployment_waits_for = Some(wait));
        let requests = (0..20).map(async |number| {
            expect_unknown(&cloud, &http, KEY_FOR_ALL, name, number % 2 == 0).await;
        });
        let lookup = async {
            cloud.lookup_waits().await;
            // Until then, all of them should wait
            sleep(Duration::from_millis(200)).await;
            answer.send(()).unwrap();
        };
        tokio::join!(join_all(requests), lookup);
    }
    assert_eq!(cloud.lookups().len(), 2);
    cloud.until_remembered(&[]).await;
}

#[tokio::test]
async fn a_client_that_does_not_wait_for_the_answer_leaves_nothing_behind() {
    let cloud = Cloud::start().await;
    let http = Client::new();
    for (name, stream) in [
        ("nothing", false),
        ("nothing", true),
        ("model-1@nowhere", false),
        ("model-1@nowhere", true),
    ] {
        let (answer, wait) = oneshot::channel();
        cloud.set(|outside| outside.deployment_waits_for = Some(wait));
        let request = reply(request(&cloud, &http, KEY_FOR_ALL, name, stream));
        let short = Duration::from_millis(300);
        timeout(short, request).await.expect_err("an answer");
        cloud.lookup_waits().await;
        answer.send(()).unwrap();
        cloud.until_remembered(&[]).await;
    }
}
