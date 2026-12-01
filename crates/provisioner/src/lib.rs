pub mod akash;
pub mod aws_client;
pub mod aws_ec2;
pub mod openstack;
pub mod prime_intellect;

use anyhow::Result;
use async_trait::async_trait;
use neargpu_protocol::{ProviderKind, ProviderRecord, WorkerBootstrapPayload};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnWorkerRequest {
    pub instance_type: String,
    pub vram_required_mb: u32,
    pub container_image: String,
    pub bootstrap: WorkerBootstrapPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceHandle {
    pub provider_kind: ProviderKind,
    pub instance_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Pending,
    Running,
    Terminated,
    Unknown,
}

#[async_trait]
pub trait ComputeProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle>;
    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceState>;
    async fn terminate(&self, handle: &InstanceHandle) -> Result<()>;
}

pub async fn build_provider_from_record(record: &ProviderRecord) -> Result<Box<dyn ComputeProvider>> {
    match record.kind {
        ProviderKind::AwsEc2 => {
            let p = aws_ec2::AwsEc2Provider::new(
                record.endpoint_url.clone(),
                record.region.clone(),
            )
            .await?;
            Ok(Box::new(p))
        }
        ProviderKind::Akash => Ok(Box::new(akash::AkashProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://console-api.akash.network".to_string()),
            std::env::var("AKASH_CONSOLE_API_KEY").unwrap_or_default(),
        ))),
        ProviderKind::Openstack => Ok(Box::new(openstack::OpenStackProvider::new(
            record
                .endpoint_url
                .clone()
                .unwrap_or_else(|| "https://compute.openstack.internal/v2.1".to_string()),
            std::env::var("OS_AUTH_TOKEN").unwrap_or_default(),
        ))),
        ProviderKind::PrimeIntellect | ProviderKind::Runpod => {
            Ok(Box::new(prime_intellect::PrimeIntellectProvider::new(
                record
                    .endpoint_url
                    .clone()
                    .unwrap_or_else(|| "https://api.primeintellect.ai/api/v1".to_string()),
                std::env::var("PRIME_INTELLECT_API_KEY").unwrap_or_default(),
            )))
        }
    }
}
