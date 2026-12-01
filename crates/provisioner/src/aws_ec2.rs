use crate::{
    ComputeProvider, InstanceHandle, InstanceState, SpawnWorkerRequest,
    aws_client::{AwsEndpointOptions, build_ec2_client},
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use aws_sdk_ec2::types::{InstanceType, ResourceType, Tag, TagSpecification};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use neargpu_protocol::ProviderKind;
use tracing::info;

pub struct AwsEc2Provider {
    client: aws_sdk_ec2::Client,
    ami_id: String,
}

impl AwsEc2Provider {
    pub async fn new(endpoint_url: Option<String>, region: String) -> Result<Self> {
        let opts = AwsEndpointOptions {
            endpoint_url,
            region,
            ca_bundle_path: None,
        };
        let client = build_ec2_client(&opts).await?;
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
        let bootstrap_json =
            serde_json::to_vec(&req.bootstrap).context("failed serializing worker bootstrap")?;
        let user_data_b64 = BASE64.encode(&bootstrap_json);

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
            "spawned EC2 GPU worker instance"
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

    async fn terminate(&self, handle: &InstanceHandle) -> Result<()> {
        self.client
            .terminate_instances()
            .instance_ids(&handle.instance_id)
            .send()
            .await
            .context("ec2:TerminateInstances failed")?;
        info!(instance_id = %handle.instance_id, "terminated EC2 GPU worker instance");
        Ok(())
    }
}
