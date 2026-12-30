use crate::{
    ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest, Termination,
    aws_client::{AwsEndpointOptions, build_ec2_client_with_credentials},
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use aws_sdk_ec2::{
    error::ProvideErrorMetadata,
    types::{InstanceType, ResourceType, Tag, TagSpecification},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::{ProviderKind, ProviderRuntimeCredentials, WorkerBootstrapPayload};
use tracing::info;

const BOOTSTRAP_MARKER_PREFIX: &str = "# WORKER_BOOTSTRAP_B64=";

/// Renders an executable `#!/usr/bin/env bash` cloud-init script for Linux EC2 GPU instances
/// that also embeds a deterministic `# WORKER_BOOTSTRAP_B64=` marker line so offline
/// `neargpu-local-reconciler` can decode the payload without running Docker-in-Docker.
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
WORKER_BOOTSTRAP_JSON=\"$(printf '%s' '{payload_b64}' | base64 -d)\"\n\
export WORKER_BOOTSTRAP_JSON\n\
if command -v neargpu-node-agent >/dev/null 2>&1; then\n\
  exec neargpu-node-agent\n\
else\n\
  exec docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON \"{container_image}\"\n\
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
        Ok(Self { client, ami_id })
    }
}

#[async_trait]
impl ComputeProvider for AwsEc2Provider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::AwsEc2
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle> {
        let script = render_cloud_init_script(&req.container_image, &req.bootstrap)?;
        let user_data_b64 = BASE64.encode(script.as_bytes());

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

        let resp = self
            .client
            .run_instances()
            .image_id(&self.ami_id)
            .instance_type(InstanceType::from(req.instance_type.as_str()))
            .min_count(1)
            .max_count(1)
            .user_data(user_data_b64)
            .tag_specifications(tag_spec)
            .send()
            .await
            .context("ec2:RunInstances failed")?;

        let instance = resp
            .instances()
            .first()
            .ok_or_else(|| anyhow!("ec2:RunInstances returned empty instances list"))?;
        let instance_id = instance
            .instance_id()
            .ok_or_else(|| anyhow!("ec2:RunInstances missing instance_id"))?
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

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState> {
        let resp = self
            .client
            .describe_instances()
            .instance_ids(&handle.instance_id)
            .send()
            .await
            .context("ec2:DescribeInstances failed")?;

        for res in resp.reservations() {
            for inst in res.instances() {
                if let Some(state) = inst.state().and_then(|s| s.name()) {
                    return Ok(match state.as_str() {
                        "pending" => InstanceState::Pending,
                        "running" => InstanceState::Running,
                        "shutting-down" | "terminated" | "stopping" | "stopped" => {
                            InstanceState::Terminated
                        }
                        _ => InstanceState::Unknown,
                    });
                }
            }
        }
        Ok(InstanceState::Unknown)
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .client
            .terminate_instances()
            .instance_ids(&handle.instance_id)
            .send()
            .await;
        if let Err(err) = &answer
            && err.code() == Some("InvalidInstanceID.NotFound")
        {
            return Ok(Termination::NotKnown);
        }
        answer.context("ec2:TerminateInstances failed")?;
        info!(instance_id = %handle.instance_id, "terminated EC2 GPU worker instance");
        Ok(Termination::Accepted)
    }
}
