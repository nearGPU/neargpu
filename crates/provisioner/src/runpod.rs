use crate::{
    CREATE_ATTEMPTS, ComputeProvider, InstanceHandle, InstanceState, InstanceStatus, SpawnError,
    SpawnFailure, SpawnWorkerRequest, Termination, api_client, read_termination,
    spawn_error::send_order, status::ask_about_machine,
};
use anyhow::Result;
use async_trait::async_trait;
use neargpu_protocol::ProviderKind;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tracing::warn;

/// The CUDA version that the worker image needs. The release workflow reads this line, and
/// stops if the image asks for another one.
const DEFAULT_MIN_CUDA_VERSION: &str = "12.8";

/// Dedicated RunPod GPU Pod REST v2 Provider (`https://api.runpod.io/v2`).
/// Provisions secure GPU container pods with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL=1`
/// injected and zero inbound ports.
pub struct RunPodProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    /// The lowest CUDA version that a host may offer. With `None`, any host will do.
    min_cuda_version: Option<String>,
}

#[derive(Deserialize)]
struct Pod {
    id: String,
}

/// Reads the value of `RUNPOD_MIN_CUDA_VERSION`. It is blank for an image that doesn't use CUDA.
fn min_cuda_version(setting: Option<&str>) -> Option<String> {
    let version = setting.unwrap_or(DEFAULT_MIN_CUDA_VERSION).trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// Reads what RunPod says about a pod. Its answer also holds the order with all secrets, so nothing but
/// these numbers goes into the message.
fn read_pod(pod: &Value) -> InstanceStatus {
    let restarts = &pod["restarts"];
    let count = restarts["count"].as_u64();
    let exit_code = restarts["lastExitCode"].as_i64();
    // RunPod's definition doesn't say what a pod is called between two restarts. One that we let fail
    // on 1 January 2027 stayed `RUNNING`. But `EXITED` isn't the end either while restarts are left.
    let stays_down = match restarts["policy"].as_str() {
        Some("NEVER") => true,
        Some("ON_FAILURE") if exit_code == Some(0) => true,
        _ => {
            let most = restarts["max"].as_u64();
            count.zip(most).is_some_and(|(count, most)| count >= most)
        }
    };
    let state = match pod["status"].as_str() {
        Some("PROVISIONING" | "STARTING") => InstanceState::Pending,
        Some("RUNNING") => InstanceState::Running,
        Some("EXITED") if !stays_down => InstanceState::Pending,
        Some("EXITED" | "ERROR" | "TERMINATED") => InstanceState::Terminated,
        _ => InstanceState::Unknown,
    };
    let message = count.zip(exit_code).map(|(count, code)| {
        let restarts = if count == 1 { "restart" } else { "restarts" };
        format!("{count} {restarts}, last exit code {code}")
    });
    InstanceStatus { state, message }
}

impl RunPodProvider {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self {
            http: api_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            min_cuda_version: min_cuda_version(
                std::env::var("RUNPOD_MIN_CUDA_VERSION").ok().as_deref(),
            ),
        }
    }

    /// Creates a pod, or finds the one that an earlier call with the same key has created.
    async fn create_pod(
        &self,
        key: &str,
        body: &Value,
        secrets: &[&str],
    ) -> Result<Pod, SpawnError> {
        let order = self
            .http
            .post(format!("{}/pods", self.base_url))
            .bearer_auth(&self.api_key)
            .header("Idempotency-Key", key)
            .json(body);
        send_order(order, secrets).await
    }
}

#[async_trait]
impl ComputeProvider for RunPodProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Runpod
    }

    async fn spawn(&self, req: &SpawnWorkerRequest) -> Result<InstanceHandle, SpawnError> {
        let bootstrap_str = serde_json::to_string(&req.bootstrap).map_err(SpawnError::unsent)?;
        let disk_gb = ((req.vram_required_mb as f64) / 1024.0 * 2.0)
            .ceil()
            .max(40.0) as u32;

        let mut gpu = json!({
            "id": req.instance_type,
            "count": 1
        });
        if let Some(version) = &self.min_cuda_version {
            gpu["minCudaVersion"] = json!(version);
        }

        let body = json!({
            "name": format!("ngpu-{}-{}", req.bootstrap.model_id, req.bootstrap.deployment_id),
            "image": req.container_image,
            "gpu": gpu,
            "disk": disk_gb,
            // The worker exits with 0 once nobody needs it, and RunPod then deletes the pod. After
            // a failure, such as a download that broke off, it gets three more tries first.
            "restarts": {
                "policy": "ON_FAILURE",
                "max": 3,
                "terminateOnExit": true
            },
            "env": {
                "WORKER_BOOTSTRAP_JSON": bootstrap_str,
                "WORKER_USE_TUNNEL": "1"
            }
        });

        let secrets = req.secrets(&[&self.api_key]);
        let mut attempt = 1;
        let pod = loop {
            let err = match self.create_pod(&req.worker_id, &body, &secrets).await {
                Ok(pod) => break pod,
                Err(err) => err,
            };
            // Only a refusal says that there is no pod
            let refused = err.failure != SpawnFailure::NoClearAnswer;
            if refused || attempt == CREATE_ATTEMPTS {
                return Err(err);
            }
            warn!(
                worker_id = %req.worker_id,
                attempt,
                error = %format!("{err:#}"),
                "RunPod gave no clear answer to a create call; repeating it"
            );
            tokio::time::sleep(Duration::from_secs(attempt.into())).await;
            attempt += 1;
        };

        Ok(InstanceHandle {
            provider_kind: ProviderKind::Runpod,
            instance_id: pod.id,
        })
    }

    async fn status(&self, handle: &InstanceHandle) -> Result<InstanceStatus> {
        let question = self
            .http
            .get(format!("{}/pods/{}", self.base_url, handle.instance_id))
            .bearer_auth(&self.api_key);
        ask_about_machine(question, read_pod).await
    }

    async fn terminate(&self, handle: &InstanceHandle) -> Result<Termination> {
        let answer = self
            .http
            .delete(format!("{}/pods/{}", self.base_url, handle.instance_id))
            .bearer_auth(&self.api_key)
            .send()
            .await?;
        read_termination(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_server::ApiStandIn, tests::sample_request};

    #[tokio::test]
    async fn a_pod_is_asked_for_on_hosts_that_can_run_the_image() {
        for (setting, asked_for) in [
            (None, Some("12.8")),
            (Some("13.0"), Some("13.0")),
            // For an image without CUDA
            (Some(" "), None),
        ] {
            let mut api = ApiStandIn::answering("201 Created", r#"{"id":"machine-1"}"#).await;
            let mut provider = RunPodProvider::new(api.url.clone(), "key".to_string());
            provider.min_cuda_version = min_cuda_version(setting);
            provider.spawn(&sample_request()).await.unwrap();

            let request = api.next_request().await;
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            let mut gpu = json!({ "id": "gpu", "count": 1 });
            if let Some(version) = asked_for {
                gpu["minCudaVersion"] = json!(version);
            }
            assert_eq!(body["gpu"], gpu, "{setting:?}");
        }
    }

    #[test]
    fn a_pod_has_ended_once_nothing_starts_its_worker_again() {
        let none = Value::Null;
        for (policy, max, count, exit_code, ended) in [
            // With the policy of our orders: before, between and after the restarts
            ("ON_FAILURE", json!(3), json!(0), json!(1), false),
            ("ON_FAILURE", json!(3), json!(1), json!(1), false),
            ("ON_FAILURE", json!(3), json!(2), json!(137), false),
            ("ON_FAILURE", json!(3), json!(3), json!(1), true),
            // A worker that nobody needs any more
            ("ON_FAILURE", json!(3), json!(0), json!(0), true),
            ("ON_FAILURE", json!(3), json!(2), json!(0), true),
            // Nothing says that it is over
            ("ON_FAILURE", json!(3), json!(0), none.clone(), false),
            ("ON_FAILURE", json!(3), none.clone(), json!(1), false),
            ("", none.clone(), none.clone(), none.clone(), false),
            ("ALWAYS", json!(3), json!(2), json!(0), false),
            ("ALWAYS", json!(3), json!(3), json!(0), true),
            ("ALWAYS", none.clone(), json!(99), json!(1), false),
            ("NEVER", none.clone(), json!(0), json!(1), true),
        ] {
            let restarts = json!({
                "policy": policy, "max": max, "count": count, "lastExitCode": exit_code,
                "terminateOnExit": true,
            });
            let state = read_pod(&json!({ "status": "EXITED", "restarts": restarts })).state;
            assert_eq!(state == InstanceState::Terminated, ended, "{restarts}");
            assert_eq!(state == InstanceState::Pending, !ended, "{restarts}");
        }
        let without = read_pod(&json!({ "status": "EXITED" }));
        assert_eq!(without, InstanceState::Pending.into());
    }

    #[test]
    fn the_message_about_a_pod_has_its_restarts_and_the_last_exit_code() {
        for (count, exit_code, expected) in [
            (json!(0), Value::Null, None),
            (json!(0), json!(1), Some("0 restarts, last exit code 1")),
            (json!(1), json!(1), Some("1 restart, last exit code 1")),
            (json!(2), json!(137), Some("2 restarts, last exit code 137")),
            (json!("2"), json!("137"), None),
        ] {
            let restarts = json!({ "count": count, "lastExitCode": exit_code });
            let status = read_pod(&json!({ "status": "RUNNING", "restarts": restarts }));
            assert_eq!(status.message.as_deref(), expected, "{restarts}");
            assert_eq!(status.state, InstanceState::Running);
        }
    }
}
