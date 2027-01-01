pub mod akash;
pub mod aws_client;
pub mod aws_ec2;
pub mod openstack;
pub mod prime_intellect;
mod redirects;
pub mod runpod;
mod spawn_error;
mod status;
#[cfg(test)]
mod test_server;

use anyhow::Result;
use async_trait::async_trait;
use neargpu_protocol::{
    ProviderKind, ProviderRecord, ProviderRuntimeCredentials, WorkerBootstrapPayload,
};
pub use redirects::{describe_redirect, http_client, successful};
use serde::{Deserialize, Serialize};
use spawn_error::without_secrets;
pub use spawn_error::{SpawnError, SpawnFailure};
pub use status::{InstanceState, InstanceStatus};
use std::time::Duration;

/// How long a provider may take to answer a call completely.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(30);

/// How many bytes of an answer are read. What RunPod says about a pod holds the whole order.
pub(crate) const LONGEST_ANSWER: usize = 1024 * 1024;

/// How often a create call is sent at most. After a timeout, a broken connection or a server error,
/// nobody knows whether there is a machine now. RunPod and EC2 then get the same call again, and
/// return the machine if there is one.
pub(crate) const CREATE_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnWorkerRequest {
    /// Different for each machine. RunPod and EC2 recognize a repeated create call by it.
    pub worker_id: String,
    pub instance_type: String,
    pub vram_required_mb: u32,
    pub container_image: String,
    pub bootstrap: WorkerBootstrapPayload,
}

impl SpawnWorkerRequest {
    /// The secrets that the provider gets with the order. A driver adds its login, and the order itself if
    /// it sends it in Base64, where nobody would recognize the secrets.
    pub(crate) fn secrets<'a>(&'a self, others: &[&'a str]) -> Vec<&'a str> {
        let own = worker_secrets(&self.bootstrap);
        own.chain(others.iter().copied()).collect()
    }
}

/// The secrets that a worker gets with its order.
fn worker_secrets(order: &WorkerBootstrapPayload) -> impl Iterator<Item = &str> {
    [
        order.s3_access_key_id.as_deref(),
        order.s3_secret_access_key.as_deref(),
        Some(order.join_token.as_str()),
        order.cluster_token.as_deref(),
    ]
    .into_iter()
    .flatten()
}

/// Makes one short line of what a provider or a worker says about a machine, or nothing if it is blank.
/// A text that repeats a secret of the machine's order or the login at the provider is left out as a
/// whole, with a note in its place.
pub fn clean_message(
    text: &str,
    order: &WorkerBootstrapPayload,
    provider: &ProviderRecord,
) -> Option<String> {
    let mut login = aws_keys(provider.credentials.as_ref());
    login.push(resolve_api_key(provider));
    let login = login.iter().map(String::as_str);
    without_secrets(
        text,
        &worker_secrets(order).chain(login).collect::<Vec<_>>(),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceHandle {
    pub provider_kind: ProviderKind,
    pub instance_id: String,
}

/// What a provider answered when it was asked to delete a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// It deletes the machine.
    Accepted,
    /// It doesn't know the machine. Either the machine has gone, or it is so new that the provider
    /// doesn't find it yet.
    NotKnown,
}

/// Every call fails when the provider has not answered it within `CALL_LIMIT`. Only `spawn` can take
/// longer, where it repeats the call.
#[async_trait]
pub trait ComputeProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle, SpawnError>;
    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceStatus>;
    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination>;
}

/// The HTTP client of a driver that works without an SDK.
pub(crate) fn api_client() -> reqwest::Client {
    http_client()
        .timeout(CALL_LIMIT)
        .build()
        .expect("building an HTTP client needs nothing from outside")
}

/// The body of an answer, or nothing if it is longer than `limit` bytes.
pub(crate) async fn read_body(
    mut answer: reqwest::Response,
    limit: usize,
) -> reqwest::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    while let Some(part) = answer.chunk().await? {
        body.extend_from_slice(&part);
        if body.len() > limit {
            return Ok(None);
        }
    }
    Ok(Some(body))
}

/// Reads the answer to a `DELETE` request for a machine.
pub(crate) fn read_termination(answer: reqwest::Response) -> Result<Termination> {
    if answer.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Termination::NotKnown);
    }
    successful(answer)?;
    Ok(Termination::Accepted)
}

/// The environment variable with the API key of a provider whose record has none.
fn api_key_variable(kind: &ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Akash => Some("AKASH_CONSOLE_API_KEY"),
        ProviderKind::Openstack => Some("OS_AUTH_TOKEN"),
        ProviderKind::PrimeIntellect => Some("PRIME_INTELLECT_API_KEY"),
        ProviderKind::Runpod => Some("RUNPOD_API_KEY"),
        // AWS has keys of its own kind, and our own nodes need none
        ProviderKind::AwsEc2 | ProviderKind::RemoteNode => None,
    }
}

fn resolve_api_key(record: &ProviderRecord) -> String {
    let stored = record.credentials.as_ref().and_then(|c| c.api_key.clone());
    let from_env = || std::env::var(api_key_variable(&record.kind)?).ok();
    stored.or_else(from_env).unwrap_or_default()
}

/// The keys for AWS itself, if the provider has some of its own.
pub(crate) fn aws_keys(credentials: Option<&ProviderRuntimeCredentials>) -> Vec<String> {
    let keys = credentials.into_iter().flat_map(|credentials| {
        [
            &credentials.aws_access_key_id,
            &credentials.aws_secret_access_key,
            &credentials.aws_session_token,
        ]
    });
    keys.flatten().cloned().collect()
}

pub async fn build_provider_from_record(
    record: &ProviderRecord,
) -> Result<Box<dyn ComputeProvider>> {
    match record.kind {
        ProviderKind::AwsEc2 => {
            let p = aws_ec2::AwsEc2Provider::new_with_credentials(
                record.endpoint_url.clone(),
                record.region.clone(),
                record.credentials.as_ref(),
            )
            .await?;
            Ok(Box::new(p))
        }
        ProviderKind::Akash => Ok(Box::new(akash::AkashProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://console-api.akash.network".to_string()),
            resolve_api_key(record),
        ))),
        ProviderKind::Openstack => Ok(Box::new(openstack::OpenStackProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://compute.openstack.internal/v2.1".to_string()),
            resolve_api_key(record),
        ))),
        ProviderKind::PrimeIntellect => Ok(Box::new(prime_intellect::PrimeIntellectProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://api.primeintellect.ai/api/v1".to_string()),
            resolve_api_key(record),
        ))),
        ProviderKind::Runpod => Ok(Box::new(runpod::RunPodProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://api.runpod.io/v2".to_string()),
            resolve_api_key(record),
        ))),
        ProviderKind::RemoteNode => Err(anyhow::anyhow!(
            "remote-node providers operate over /internal/tunnel WebSockets rather than ComputeProvider::spawn"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        aws_ec2::{decode_bootstrap_from_user_data_bytes, render_cloud_init_script},
        spawn_error::tests::LEFT_OUT,
        test_server::ApiStandIn,
    };
    use neargpu_protocol::{EngineKind, ModelEngineConfig};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    pub(crate) fn sample_bootstrap() -> WorkerBootstrapPayload {
        WorkerBootstrapPayload {
            deployment_id: "dep-1".to_string(),
            model_id: "qwen-coder".to_string(),
            s3_uri: "s3://weights/qwen.gguf".to_string(),
            s3_endpoint_url: Some("https://acct.r2.cloudflarestorage.com".to_string()),
            s3_region: "auto".to_string(),
            s3_access_key_id: Some("r2-id".to_string()),
            s3_secret_access_key: Some("r2-secret".to_string()),
            engine: EngineKind::LlamaServer,
            vram_required_mb: 24576,
            engine_config: ModelEngineConfig {
                context_length: 32768,
                tool_call_grammar: true,
                cache_reuse_tokens: 256,
                speculative_decoding: None,
                extra_args: vec!["--no-mmap".to_string()],
            },
            lora_adapters: vec![],
            gang: None,
            gateway_control_url: "https://gw.example.com".to_string(),
            join_token: "join-uuid-1234".to_string(),
            worker_id: Some("wrk-1".to_string()),
            idle_timeout_sec: None,
            cluster_token: Some("cluster-tok-xyz".to_string()),
        }
    }

    pub(crate) fn sample_request() -> SpawnWorkerRequest {
        SpawnWorkerRequest {
            worker_id: "wrk-1".to_string(),
            instance_type: "gpu".to_string(),
            vram_required_mb: 24576,
            container_image: "worker".to_string(),
            bootstrap: sample_bootstrap(),
        }
    }

    /// The providers that recognize a repeated create call, each with its answer when there is a machine.
    const RECOGNIZE_REPEATS: [(ProviderKind, &str, &str); 2] = [
        (ProviderKind::Runpod, "201 Created", r#"{"id":"machine-1"}"#),
        (
            ProviderKind::AwsEc2,
            "200 OK",
            "<RunInstancesResponse><instancesSet><item><instanceId>machine-1</instanceId></item>\
             </instancesSet></RunInstancesResponse>",
        ),
    ];

    /// Every kind of provider that rents out machines.
    pub(crate) const CLOUDS: [ProviderKind; 5] = [
        ProviderKind::AwsEc2,
        ProviderKind::Runpod,
        ProviderKind::Akash,
        ProviderKind::Openstack,
        ProviderKind::PrimeIntellect,
    ];

    /// The key with which the Gateway logs in to each of them.
    pub(crate) const LOGIN: &str = "provider-login-0123456789";

    fn provider_at(
        kind: &ProviderKind,
        url: Option<&str>,
        credentials: Option<ProviderRuntimeCredentials>,
    ) -> ProviderRecord {
        ProviderRecord {
            id: "cloud".to_string(),
            name: "Cloud".to_string(),
            kind: kind.clone(),
            endpoint_url: url.map(str::to_string),
            region: "us-east-1".to_string(),
            credentials,
            s3_endpoint_url: None,
        }
    }

    /// The driver of a provider whose API is at `url`, and a machine to ask about.
    pub(crate) async fn cloud_at(
        kind: &ProviderKind,
        url: &str,
    ) -> (Box<dyn ComputeProvider>, InstanceHandle) {
        let login = ProviderRuntimeCredentials {
            api_key: Some(LOGIN.to_string()),
            aws_access_key_id: Some(LOGIN.to_string()),
            aws_secret_access_key: Some(LOGIN.to_string()),
            ..Default::default()
        };
        let record = provider_at(kind, Some(url), Some(login));
        let machine = InstanceHandle {
            provider_kind: kind.clone(),
            instance_id: "machine-1".to_string(),
        };
        (build_provider_from_record(&record).await.unwrap(), machine)
    }

    #[test]
    fn a_message_repeats_neither_the_secrets_of_the_order_nor_the_login() {
        let order = sample_bootstrap();
        let login = ProviderRuntimeCredentials {
            api_key: Some("provider-key".to_string()),
            aws_access_key_id: Some("aws-id".to_string()),
            aws_secret_access_key: Some("aws-secret".to_string()),
            aws_session_token: Some("aws-session".to_string()),
            ..Default::default()
        };
        let provider = provider_at(&ProviderKind::Runpod, None, Some(login));
        let clean = |text: &str| clean_message(text, &order, &provider);
        for secret in [
            "r2-id",
            "r2-secret",
            "join-uuid-1234",
            "cluster-tok-xyz",
            "provider-key",
            "aws-id",
            "aws-secret",
            "aws-session",
        ] {
            let text = format!("No host was found for {secret}.");
            assert_eq!(clean(&text).as_deref(), Some(LEFT_OUT), "{secret}");
        }
        let text = "No host\nwas found.";
        assert_eq!(clean(text).as_deref(), Some("No host was found."));
        assert_eq!(clean(" \n"), None);
    }

    #[test]
    fn a_message_does_not_repeat_a_login_from_the_environment_either() {
        const KEY: &str = "key-of-this-test";
        let variables = CLOUDS.iter().filter_map(api_key_variable);
        if variables
            .clone()
            .all(|name| std::env::var(name).as_deref() == Ok(KEY))
        {
            for kind in CLOUDS {
                let provider = provider_at(&kind, None, None);
                let text = clean_message(KEY, &sample_bootstrap(), &provider).unwrap();
                // AWS has keys of another kind
                let expected = match kind {
                    ProviderKind::AwsEc2 => KEY,
                    _ => LEFT_OUT,
                };
                assert_eq!(text, expected, "{kind:?}");
            }
            return;
        }
        // Other tests read the environment as well, so this one runs again in a process of its own
        let name = "tests::a_message_does_not_repeat_a_login_from_the_environment_either";
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .envs(variables.map(|name| (name, KEY)))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&run.stdout);
        assert!(report.contains("1 passed"), "{report}");
    }

    #[tokio::test]
    async fn every_call_fails_when_the_provider_has_not_answered_for_30_seconds() {
        for kind in CLOUDS {
            for call in ["spawn", "status", "terminate"] {
                let mut api = ApiStandIn::silent().await;
                let (provider, machine) = cloud_at(&kind, &api.url).await;
                let failed = tokio::spawn(async move {
                    match call {
                        "spawn" => {
                            let error = provider.spawn(&sample_request()).await.unwrap_err();
                            assert_eq!(error.failure, SpawnFailure::NoClearAnswer);
                            error.to_string() == "no answer within 30 seconds"
                        }
                        "status" => provider.status(&machine).await.is_err(),
                        _ => provider.terminate(&machine).await.is_err(),
                    }
                });
                // Nobody knows then whether there is a machine, so these two get the call again
                let repeats = call == "spawn" && RECOGNIZE_REPEATS.iter().any(|(k, ..)| *k == kind);
                let attempts = if repeats { 3 } else { 1 };
                for attempt in 1..=attempts {
                    let name = format!("{kind:?}: {call}, attempt {attempt} of {attempts}");
                    api.next_request().await;
                    // From now on the driver does nothing but wait, so the clock can jump ahead
                    tokio::time::pause();
                    tokio::time::sleep(Duration::from_secs(25)).await;
                    assert!(!failed.is_finished(), "{name} ended too early");
                    assert_eq!(api.other_requests(), 0, "{name} ended too early");
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    assert_eq!(failed.is_finished(), attempt == attempts, "{name}");
                    tokio::time::resume();
                }
                assert!(failed.await.unwrap(), "{kind:?}: {call} succeeded");
            }
        }
    }

    #[tokio::test]
    async fn a_create_call_whose_answer_got_lost_is_repeated_and_finds_the_same_machine() {
        for (kind, status, body) in RECOGNIZE_REPEATS {
            let answers = [("502 Bad Gateway", ""), (status, body)];
            let mut api = ApiStandIn::answering_in_turn(&answers).await;
            let (provider, machine) = cloud_at(&kind, &api.url).await;
            let created = provider.spawn(&sample_request()).await.unwrap();
            assert_eq!(created.instance_id, machine.instance_id, "{kind:?}");

            let mut bodies = Vec::new();
            for _ in answers {
                let request = api.next_request().await;
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                let key = match kind {
                    ProviderKind::AwsEc2 => body.split('&').any(|p| p == "ClientToken=wrk-1"),
                    _ => head
                        .lines()
                        .any(|l| l.eq_ignore_ascii_case("idempotency-key: wrk-1")),
                };
                assert!(key, "{kind:?}: {request}");
                bodies.push(body.to_string());
            }
            assert_eq!(bodies[0], bodies[1], "{kind:?}");
        }
    }

    #[tokio::test]
    async fn a_create_call_that_the_provider_refuses_is_not_repeated() {
        for (kind, ..) in RECOGNIZE_REPEATS {
            for status in ["400 Bad Request", "401 Unauthorized", "409 Conflict"] {
                let mut api = ApiStandIn::answering(status, "").await;
                let (provider, _) = cloud_at(&kind, &api.url).await;
                assert!(provider.spawn(&sample_request()).await.is_err());
                assert_eq!(api.other_requests(), 1, "{kind:?}: {status}");
            }
        }
    }

    #[tokio::test]
    async fn a_deletion_is_accepted_or_the_machine_is_not_known_or_the_call_fails() {
        for kind in CLOUDS {
            let answers = match kind {
                ProviderKind::AwsEc2 => [
                    ("200 OK", "<TerminateInstancesResponse/>"),
                    (
                        "400 Bad Request",
                        "<Response><Errors><Error><Code>InvalidInstanceID.NotFound</Code>\
                         <Message>The instance ID does not exist</Message></Error></Errors></Response>",
                    ),
                    (
                        "400 Bad Request",
                        "<Response><Errors><Error><Code>UnauthorizedOperation</Code>\
                         <Message>Not allowed</Message></Error></Errors></Response>",
                    ),
                ],
                _ => [
                    ("204 No Content", ""),
                    ("404 Not Found", ""),
                    ("400 Bad Request", ""),
                ],
            };
            let mut outcomes = Vec::new();
            for (status, body) in answers {
                let api = ApiStandIn::answering(status, body).await;
                let (provider, machine) = cloud_at(&kind, &api.url).await;
                outcomes.push(provider.terminate(&machine).await.ok());
            }
            let expected = [
                Some(Termination::Accepted),
                Some(Termination::NotKnown),
                None,
            ];
            assert_eq!(outcomes, expected, "{kind:?}");
        }
    }

    /// Every answer with which a server sends a request on to another address.
    const REDIRECTS: [&str; 5] = [
        "301 Moved Permanently",
        "302 Found",
        "303 See Other",
        "307 Temporary Redirect",
        "308 Permanent Redirect",
    ];

    #[tokio::test]
    async fn no_call_goes_on_to_another_server() {
        let mut calls = Vec::new();
        for kind in CLOUDS {
            for status in REDIRECTS {
                for call in ["spawn", "status", "terminate"] {
                    let kind = kind.clone();
                    calls.push(tokio::spawn(async move {
                        let mut other = ApiStandIn::answering("200 OK", r#"{"id":"pod-1"}"#).await;
                        let redirect = format!("{status}\r\nLocation: {}/pods?hidden", other.url);
                        let api = ApiStandIn::answering(&redirect, "").await;
                        let (provider, machine) = cloud_at(&kind, &api.url).await;
                        let error = match call {
                            "spawn" => {
                                let error = provider.spawn(&sample_request()).await.unwrap_err();
                                assert_eq!(error.failure, SpawnFailure::NoClearAnswer);
                                format!("{error:#}")
                            }
                            "status" => {
                                format!("{:#}", provider.status(&machine).await.unwrap_err())
                            }
                            _ => format!("{:#}", provider.terminate(&machine).await.unwrap_err()),
                        };
                        let problem = format!("{kind:?}: {call} after {status}: {error}");
                        let named = error.contains(&format!(" to {}, which is not ", other.url));
                        assert!(named && !error.contains("hidden"), "{problem}");
                        assert_eq!(other.other_requests(), 0, "{problem}");
                    }));
                }
            }
        }
        for call in calls {
            call.await.unwrap();
        }
    }

    /// The drivers that work without a library of the provider. The one for EC2 follows no redirect.
    pub(crate) fn rest_clouds() -> impl Iterator<Item = ProviderKind> {
        CLOUDS
            .into_iter()
            .filter(|kind| *kind != ProviderKind::AwsEc2)
    }

    #[tokio::test]
    async fn a_deletion_follows_a_redirect_within_the_api() {
        for kind in rest_clouds() {
            for status in REDIRECTS {
                let redirect = format!("{status}\r\nLocation: /moved/machine-1/");
                let answers = [(redirect.as_str(), ""), ("204 No Content", "")];
                let mut api = ApiStandIn::answering_in_turn(&answers).await;
                let (provider, machine) = cloud_at(&kind, &api.url).await;
                let answer = provider.terminate(&machine).await.unwrap();
                assert_eq!(answer, Termination::Accepted, "{kind:?}: {status}");

                let first = api.next_request().await;
                assert!(first.starts_with("DELETE "), "{kind:?}: {first}");
                let second = api.next_request().await;
                // With 303, the machine is already deleted, and the address tells more about it
                let method = if status.starts_with("303") {
                    "GET"
                } else {
                    "DELETE"
                };
                let start = format!("{method} /moved/machine-1/ ");
                assert!(second.starts_with(&start), "{kind:?}: {status}: {second}");
                assert!(second.contains(LOGIN), "{kind:?}: {status}: {second}");
            }
        }
    }

    #[tokio::test]
    async fn a_deletion_is_not_confirmed_by_a_redirect_that_leads_nowhere() {
        for kind in CLOUDS {
            for answer in [
                "302 Found",
                "302 Found\r\nLocation: ",
                "302 Found\r\nLocation: http://",
                "300 Multiple Choices",
                "304 Not Modified",
            ] {
                let api = ApiStandIn::answering(answer, "").await;
                let (provider, machine) = cloud_at(&kind, &api.url).await;
                let answered = provider.terminate(&machine).await;
                assert!(answered.is_err(), "{kind:?}: {answer}");
            }
        }
    }

    #[tokio::test]
    async fn redirects_that_never_end_are_followed_ten_times() {
        for kind in rest_clouds() {
            let answer = "307 Temporary Redirect\r\nLocation: /once-more";
            let mut api = ApiStandIn::answering(answer, "").await;
            let (provider, machine) = cloud_at(&kind, &api.url).await;
            let error = provider.terminate(&machine).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("too many redirects"),
                "{error:#}"
            );
            assert_eq!(api.other_requests(), 11, "{kind:?}");
        }
    }

    #[test]
    fn ec2_cloud_init_script_is_valid_bash_and_round_trips_bootstrap() {
        let bootstrap = sample_bootstrap();
        let script =
            render_cloud_init_script("ghcr.io/org/worker-cuda:latest", &bootstrap).unwrap();

        assert!(script.starts_with("#!/usr/bin/env bash\n"));
        assert!(script.contains(
            "docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON"
        ));

        let decoded = decode_bootstrap_from_user_data_bytes(script.as_bytes()).unwrap();
        assert_eq!(decoded, bootstrap);

        // Also ensure legacy raw JSON UserData still decodes cleanly
        let raw_json = serde_json::to_vec(&bootstrap).unwrap();
        let decoded_raw = decode_bootstrap_from_user_data_bytes(&raw_json).unwrap();
        assert_eq!(decoded_raw, bootstrap);
    }

    #[test]
    fn akash_sdl_requests_gpu_vram_and_exposes_zero_inbound_ports() {
        let provider = akash::AkashProvider::new(
            "https://console-api.akash.network".to_string(),
            "akash-key".to_string(),
        );
        let req = SpawnWorkerRequest {
            worker_id: "wrk-1".to_string(),
            instance_type: "h100".to_string(),
            vram_required_mb: 24576,
            container_image: "ghcr.io/org/worker-cuda:latest".to_string(),
            bootstrap: sample_bootstrap(),
        };
        let sdl = provider.render_sdl(&req).unwrap();
        assert!(sdl.contains("ram: 24Gi"));
        assert!(sdl.contains("WORKER_USE_TUNNEL=1"));
        assert!(sdl.contains("WORKER_BOOTSTRAP_JSON="));
        assert!(!sdl.contains("expose:"));
    }

    #[tokio::test]
    async fn build_provider_dispatches_dedicated_runpod_driver_and_passes_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
                if let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers_str = String::from_utf8_lossy(&data[..hdr_end]);
                    let content_len = headers_str
                        .lines()
                        .find_map(|l| {
                            let lower = l.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if data.len() >= hdr_end + 4 + content_len {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&data).to_string()
        }

        let server_task = tokio::spawn(async move {
            // 1. Handle POST /pods
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("POST /pods "));
            assert!(
                req_str
                    .to_ascii_lowercase()
                    .contains("authorization: bearer rp_per_provider_secret")
            );
            let (_, body_part) = req_str.split_once("\r\n\r\n").unwrap();
            let parsed_body: serde_json::Value = serde_json::from_str(body_part).unwrap();
            assert_eq!(parsed_body["image"], "ghcr.io/org/worker-cuda:latest");
            assert_eq!(parsed_body["gpu"]["id"], "NVIDIA RTX A6000");
            assert_eq!(parsed_body["gpu"]["count"], 1);
            // The tests may run where the setting has a value
            let cuda = std::env::var("RUNPOD_MIN_CUDA_VERSION").unwrap_or("12.8".to_string());
            assert_eq!(parsed_body["gpu"]["minCudaVersion"], cuda);
            assert_eq!(parsed_body["disk"], 48);
            assert_eq!(parsed_body["env"]["WORKER_USE_TUNNEL"], "1");
            assert_eq!(
                parsed_body["restarts"],
                serde_json::json!({ "policy": "ON_FAILURE", "max": 3, "terminateOnExit": true })
            );
            assert!(
                parsed_body["env"]["WORKER_BOOTSTRAP_JSON"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
            let resp_body = r#"{"id":"pod_abc123"}"#;
            let http_resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(http_resp.as_bytes()).await.unwrap();

            // 2. Handle GET /pods/pod_abc123
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("GET /pods/pod_abc123 "));
            let resp_body = r#"{"id":"pod_abc123","status":"RUNNING"}"#;
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(http_resp.as_bytes()).await.unwrap();

            // 3. Handle DELETE /pods/pod_abc123
            let (mut stream, _) = listener.accept().await.unwrap();
            let req_str = read_http_request(&mut stream).await;
            assert!(req_str.starts_with("DELETE /pods/pod_abc123 "));
            let http_resp =
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(http_resp.as_bytes()).await.unwrap();
        });

        let record = ProviderRecord {
            id: "runpod-test".to_string(),
            name: "RunPod Test".to_string(),
            kind: ProviderKind::Runpod,
            endpoint_url: Some(format!("http://{addr}")),
            region: "eu-ro-1".to_string(),
            credentials: Some(ProviderRuntimeCredentials {
                api_key: Some("rp_per_provider_secret".to_string()),
                ..Default::default()
            }),
            s3_endpoint_url: None,
        };

        let provider = build_provider_from_record(&record).await.unwrap();
        assert_eq!(provider.kind(), ProviderKind::Runpod);

        let handle = provider
            .spawn(&SpawnWorkerRequest {
                worker_id: "wrk-1".to_string(),
                instance_type: "NVIDIA RTX A6000".to_string(),
                vram_required_mb: 24576,
                container_image: "ghcr.io/org/worker-cuda:latest".to_string(),
                bootstrap: sample_bootstrap(),
            })
            .await
            .unwrap();
        assert_eq!(handle.instance_id, "pod_abc123");
        assert_eq!(handle.provider_kind, ProviderKind::Runpod);

        let status = provider.status(&handle).await.unwrap();
        assert_eq!(status, InstanceState::Running.into());

        provider.terminate(&handle).await.unwrap();
        server_task.await.unwrap();
    }
}
