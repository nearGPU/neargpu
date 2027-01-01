//! Official Rust SDK umbrella crate for [nearGPU](https://github.com/nearGPU/neargpu),
//! re-exporting [`neargpu_protocol`] (`neargpu::protocol`) and [`neargpu_provisioner`]
//! (`neargpu::provisioner`).

pub use neargpu_protocol as protocol;
pub use neargpu_provisioner as provisioner;

pub use neargpu_protocol::{
    DeploymentRecord, EngineKind, ModelEngineConfig, ModelRecord, ProviderKind, ProviderRecord,
    ResolvedDeploymentTopology, SpeculativeDecodingConfig, SpeculativeDecodingMode,
    WorkerBootstrapPayload,
};
pub use neargpu_provisioner::{
    ComputeProvider, InstanceHandle, InstanceState, InstanceStatus, SpawnError, SpawnFailure,
    SpawnWorkerRequest, build_provider_from_record,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_protocol_and_provisioner_types() {
        let handle = InstanceHandle {
            provider_kind: ProviderKind::Runpod,
            instance_id: "pod_123".to_string(),
        };
        assert_eq!(handle.provider_kind, protocol::ProviderKind::Runpod);
        assert_eq!(InstanceState::Running, provisioner::InstanceState::Running);
    }
}
