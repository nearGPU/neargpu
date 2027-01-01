use crate::{
    CALL_LIMIT, CREATE_ATTEMPTS, ComputeProvider, InstanceHandle, InstanceState, InstanceStatus,
    SpawnError, SpawnFailure, SpawnWorkerRequest, Termination,
    aws_client::{AwsEndpointOptions, build_ec2_client_with_credentials},
    redirects::describe_redirect,
    spawn_error::{describe, without_secrets},
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use aws_sdk_ec2::{
    config::{retry::RetryConfig, timeout::TimeoutConfig},
    error::{ProvideErrorMetadata, SdkError},
    operation::run_instances::RunInstancesError,
    types::{InstanceType, ResourceType, ShutdownBehavior, Tag, TagSpecification},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::{ProviderKind, ProviderRuntimeCredentials, WorkerBootstrapPayload};
use tracing::info;

const BOOTSTRAP_MARKER_PREFIX: &str = "# WORKER_BOOTSTRAP_B64=";

/// Renders an executable `#!/usr/bin/env bash` cloud-init script for Linux EC2 GPU instances
/// that also embeds a deterministic `# WORKER_BOOTSTRAP_B64=` marker line so offline
/// `neargpu-local-reconciler` can decode the payload without running Docker-in-Docker.
///
/// The script shuts the instance down when it ends, whether the worker has ended or never started.
/// `spawn` starts instances so that AWS then deletes them, which works without the gateway.
pub fn render_cloud_init_script(
    container_image: &str,
    bootstrap: &WorkerBootstrapPayload,
) -> Result<String> {
    let bootstrap_json =
        serde_json::to_vec(bootstrap).context("failed serializing worker bootstrap")?;
    let payload_b64 = BASE64.encode(&bootstrap_json);
    Ok(format!(
        "#!/usr/bin/env bash\n\
set -euo pipefail\n\
{BOOTSTRAP_MARKER_PREFIX}{payload_b64}\n\
trap 'shutdown -h now' EXIT\n\
WORKER_BOOTSTRAP_JSON=\"$(printf '%s' '{payload_b64}' | base64 -d)\"\n\
export WORKER_BOOTSTRAP_JSON\n\
if command -v neargpu-node-agent >/dev/null 2>&1; then\n\
  neargpu-node-agent\n\
else\n\
  docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON \"{container_image}\"\n\
fi\n"
    ))
}

/// Decodes `WorkerBootstrapPayload` from decoded EC2 `UserData` bytes, supporting both
/// `#!/usr/bin/env bash` cloud-init scripts (with `# WORKER_BOOTSTRAP_B64=`) and raw JSON payloads.
pub fn decode_bootstrap_from_user_data_bytes(bytes: &[u8]) -> Result<WorkerBootstrapPayload> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        for line in text.lines() {
            if let Some(b64_payload) = line.trim().strip_prefix(BOOTSTRAP_MARKER_PREFIX) {
                let inner = BASE64
                    .decode(b64_payload.trim())
                    .context("invalid base64 in WORKER_BOOTSTRAP_B64 marker")?;
                return serde_json::from_slice::<WorkerBootstrapPayload>(&inner)
                    .context("invalid WorkerBootstrapPayload JSON in WORKER_BOOTSTRAP_B64 marker");
            }
        }
    }
    serde_json::from_slice::<WorkerBootstrapPayload>(bytes)
        .context("UserData bytes did not contain valid cloud-init marker or raw bootstrap JSON")
}

pub struct AwsEc2Provider {
    client: aws_sdk_ec2::Client,
    ami_id: String,
    /// The AWS keys of the provider, if it has some of its own
    keys: Vec<String>,
}

/// The error of a call. The library follows no redirect, but its error doesn't say where one leads.
fn explained<E>(err: SdkError<E>) -> anyhow::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    let redirect = err.raw_response().and_then(|answer| {
        describe_redirect(answer.status().as_u16(), answer.headers().get("location"))
    });
    redirect.map_or_else(|| err.into(), |problem| anyhow!(problem))
}

/// Whether EC2 doesn't know the instance that a call was about.
fn not_found<E: ProvideErrorMetadata>(err: &SdkError<E>) -> bool {
    err.code() == Some("InvalidInstanceID.NotFound")
}

/// Why `RunInstances` has failed. The library has repeated the call by then, if that can help.
fn read_failure(err: SdkError<RunInstancesError>, secrets: &[&str]) -> SpawnError {
    let status = err.raw_response().map(|answer| answer.status().as_u16());
    let Some(status @ 400..) = status else {
        let timed_out = matches!(err, SdkError::TimeoutError(_));
        return SpawnError::unanswered(timed_out, explained(err), secrets);
    };
    let clean = |text: &str| without_secrets(text, secrets);
    SpawnError {
        failure: match err.code() {
            // Sold out, although the status is that of a server error
            Some("InsufficientInstanceCapacity") => SpawnFailure::InstanceTypeRefused,
            _ => SpawnFailure::from_status(status),
        },
        summary: err
            .code()
            .and_then(clean)
            .unwrap_or_else(|| describe(status)),
        message: err.message().and_then(clean),
    }
}

impl AwsEc2Provider {
    pub async fn new(endpoint_url: Option<String>, region: String) -> Result<Self> {
        Self::new_with_credentials(endpoint_url, region, None).await
    }

    pub async fn new_with_credentials(
        endpoint_url: Option<String>,
        region: String,
        runtime_creds: Option<&ProviderRuntimeCredentials>,
    ) -> Result<Self> {
        let opts = AwsEndpointOptions {
            endpoint_url,
            region,
            ca_bundle_path: None,
        };
        let client = build_ec2_client_with_credentials(&opts, runtime_creds).await?;
        let ami_id = std::env::var("AWS_GPU_WORKER_AMI")
            .unwrap_or_else(|_| "ami-0123456789abcdef0".to_string());
        let keys = runtime_creds.into_iter().flat_map(|creds| {
            [
                creds.aws_access_key_id.clone(),
                creds.aws_secret_access_key.clone(),
                creds.aws_session_token.clone(),
            ]
        });
        Ok(Self {
            client,
            ami_id,
            keys: keys.flatten().collect(),
        })
    }
}

#[async_trait]
impl ComputeProvider for AwsEc2Provider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::AwsEc2
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle, SpawnError> {
        let script = render_cloud_init_script(&req.container_image, &req.bootstrap)
            .map_err(SpawnError::unsent)?;
        let user_data_b64 = BASE64.encode(script.as_bytes());
        let mut secrets = req.secrets(&[&user_data_b64]);
        secrets.extend(self.keys.iter().map(String::as_str));

        let tag_spec = TagSpecification::builder()
            .resource_type(ResourceType::Instance)
            .tags(
                Tag::builder()
                    .key("inference:managed")
                    .value("true")
                    .build(),
            )
            .tags(
                Tag::builder()
                    .key("inference:deployment-id")
                    .value(&req.bootstrap.deployment_id)
                    .build(),
            )
            .tags(
                Tag::builder()
                    .key("inference:model-id")
                    .value(&req.bootstrap.model_id)
                    .build(),
            )
            .tags(
                Tag::builder()
                    .key("inference:join-token")
                    .value(&req.bootstrap.join_token)
                    .build(),
            )
            .tags(
                Tag::builder()
                    .key("inference:gateway-control-url")
                    .value(&req.bootstrap.gateway_control_url)
                    .build(),
            )
            .build();

        // The SDK repeats the call by itself, so here the limit is for each attempt
        let attempts = aws_sdk_ec2::config::Builder::new()
            .retry_config(RetryConfig::standard().with_max_attempts(CREATE_ATTEMPTS))
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_attempt_timeout(CALL_LIMIT)
                    .disable_operation_timeout()
                    .build(),
            );
        let resp = self
            .client
            .run_instances()
            .client_token(&req.worker_id)
            .image_id(&self.ami_id)
            .instance_type(InstanceType::from(req.instance_type.as_str()))
            .min_count(1)
            .max_count(1)
            .user_data(&user_data_b64)
            .instance_initiated_shutdown_behavior(ShutdownBehavior::Terminate)
            .tag_specifications(tag_spec)
            .customize()
            .config_override(attempts)
            .send()
            .await
            .map_err(|err| read_failure(err, &secrets))?;

        let instance = resp.instances().first();
        let instance_id = instance
            .and_then(|instance| instance.instance_id())
            .ok_or_else(|| {
                let problem = anyhow!("ec2:RunInstances returned no instance ID");
                SpawnError::unanswered(false, problem, &secrets)
            })?
            .to_string();

        info!(
            instance_id = %instance_id,
            model_id = %req.bootstrap.model_id,
            "spawned EC2 GPU worker instance with cloud-init script"
        );

        Ok(InstanceHandle {
            provider_kind: ProviderKind::AwsEc2,
            instance_id,
        })
    }

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceStatus> {
        let answer = self
            .client
            .describe_instances()
            .instance_ids(&handle.instance_id)
            .send()
            .await;
        if answer.as_ref().is_err_and(not_found) {
            return Ok(InstanceState::NotFound.into());
        }
        let answer = answer
            .map_err(explained)
            .context("ec2:DescribeInstances failed")?;
        let reservations = answer.reservations().iter();
        let instance = reservations.flat_map(|r| r.instances()).next();
        let state = instance.and_then(|instance| instance.state()?.name());
        let state = match state.map(|name| name.as_str()) {
            Some("pending") => InstanceState::Pending,
            Some("running") => InstanceState::Running,
            Some("shutting-down" | "terminated" | "stopping" | "stopped") => {
                InstanceState::Terminated
            }
            _ => InstanceState::Unknown,
        };
        let message = instance.and_then(|instance| instance.state_reason()?.message());
        Ok(InstanceStatus {
            state,
            message: message.map(str::to_string),
        })
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .client
            .terminate_instances()
            .instance_ids(&handle.instance_id)
            .send()
            .await;
        if answer.as_ref().is_err_and(not_found) {
            return Ok(Termination::NotKnown);
        }
        answer
            .map_err(explained)
            .context("ec2:TerminateInstances failed")?;
        info!(instance_id = %handle.instance_id, "terminated EC2 GPU worker instance");
        Ok(Termination::Accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_server::ApiStandIn,
        tests::{cloud_at, sample_bootstrap, sample_request},
    };
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    /// Runs the boot script on a machine that has these programs, each with the shell code it runs.
    /// Returns the calls to them in their order, each followed by a note if it came without the
    /// bootstrap.
    fn boot(machine: &str, programs: &[(&str, &str)]) -> Vec<String> {
        let dir =
            std::env::temp_dir().join(format!("neargpu-boot-{}-{machine}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // This one is there in every case, so that the script never looks for the real one
        for (name, code) in programs.iter().chain([&("shutdown", "")]) {
            let program = dir.join(name);
            let text = format!(
                r#"#!/bin/sh
echo "{name} $*" >> "$CALLS"
case "$WORKER_BOOTSTRAP_JSON" in *join-uuid-1234*) ;; *) echo "no bootstrap" >> "$CALLS" ;; esac
{code}
"#
            );
            fs::write(&program, text).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = render_cloud_init_script("example.com/worker:1", &sample_bootstrap()).unwrap();
        fs::write(dir.join("user-data"), script).unwrap();
        Command::new("/bin/bash")
            .arg(dir.join("user-data"))
            // The system's own `shutdown` is in neither of its two folders here
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("CALLS", dir.join("calls"))
            .output()
            .unwrap();
        let calls = fs::read_to_string(dir.join("calls")).unwrap_or_default();
        fs::remove_dir_all(&dir).unwrap();
        calls.lines().map(str::to_string).collect()
    }

    const WORKER_IN_DOCKER: &str = "docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 \
                                    -e WORKER_BOOTSTRAP_JSON example.com/worker:1";

    #[test]
    fn the_boot_script_shuts_the_instance_down_once_the_worker_has_ended() {
        for (machine, worker) in [("ends", "exit 0"), ("fails", "exit 125")] {
            let calls = boot(machine, &[("docker", worker)]);
            assert_eq!(calls, [WORKER_IN_DOCKER, "shutdown -h now"], "{machine}");
        }
    }

    #[test]
    fn the_boot_script_shuts_the_instance_down_when_no_worker_can_start() {
        assert_eq!(boot("without-docker", &[]), ["shutdown -h now"]);
    }

    #[test]
    fn an_installed_worker_is_preferred_and_ends_the_instance_too() {
        let calls = boot("installed", &[("neargpu-node-agent", ""), ("docker", "")]);
        assert_eq!(calls, ["neargpu-node-agent ", "shutdown -h now"]);
    }

    #[tokio::test]
    async fn a_sold_out_type_is_refused_although_its_status_is_that_of_a_server_error() {
        let text = "We currently do not have sufficient g6.xlarge capacity in the Availability Zone \
                    you requested (us-east-1a).";
        let body = format!(
            "<Response><Errors><Error><Code>InsufficientInstanceCapacity</Code>\
             <Message>{text}</Message></Error></Errors><RequestID>request-1</RequestID></Response>"
        );
        let api = ApiStandIn::answering("500 Internal Server Error", &body).await;
        let (provider, _) = cloud_at(&ProviderKind::AwsEc2, &api.url).await;
        let expected = SpawnError {
            failure: SpawnFailure::InstanceTypeRefused,
            summary: "InsufficientInstanceCapacity".to_string(),
            message: Some(text.to_string()),
        };
        let error = provider.spawn(&sample_request()).await.unwrap_err();
        assert_eq!(error, expected);
    }

    #[tokio::test]
    async fn aws_deletes_an_instance_that_shuts_itself_down() {
        let mut api = ApiStandIn::answering("400 Bad Request", "").await;
        let creds = ProviderRuntimeCredentials {
            aws_access_key_id: Some("key".to_string()),
            aws_secret_access_key: Some("secret".to_string()),
            ..Default::default()
        };
        let region = "us-east-1".to_string();
        let provider =
            AwsEc2Provider::new_with_credentials(Some(api.url.clone()), region, Some(&creds))
                .await
                .unwrap();
        let request = SpawnWorkerRequest {
            worker_id: "wrk-1".to_string(),
            instance_type: "g6e.xlarge".to_string(),
            vram_required_mb: 24576,
            container_image: "example.com/worker:1".to_string(),
            bootstrap: sample_bootstrap(),
        };
        let _ = provider.spawn(&request).await;
        let sent = api.next_request().await;
        assert!(sent.contains("Action=RunInstances"), "{sent}");
        assert!(
            sent.contains("InstanceInitiatedShutdownBehavior=terminate"),
            "{sent}"
        );
    }
}
