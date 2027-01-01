//! What a provider says about a machine.

use crate::{LONGEST_ANSWER, read_body, successful};
use anyhow::{Context, Result};
use reqwest::{RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Pending,
    Running,
    /// It has ended, and nothing starts it again.
    Terminated,
    /// The provider doesn't know the machine. Either the machine has gone, or it is so new that the
    /// provider doesn't find it yet.
    NotFound,
    /// The provider says something that the driver doesn't understand.
    Unknown,
}

/// What a provider says about a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceStatus {
    pub state: InstanceState,
    /// Why the machine is in this state, if the provider says so. It can be about the account, and
    /// nobody has searched it for secrets yet.
    pub message: Option<String>,
}

impl From<InstanceState> for InstanceStatus {
    fn from(state: InstanceState) -> Self {
        Self {
            state,
            message: None,
        }
    }
}

/// Asks a provider about a machine. `read` finds the state in the answer.
pub(crate) async fn ask_about_machine(
    question: RequestBuilder,
    read: impl FnOnce(&Value) -> InstanceStatus,
) -> Result<InstanceStatus> {
    let answer = question.send().await?;
    if answer.status() == StatusCode::NOT_FOUND {
        return Ok(InstanceState::NotFound.into());
    }
    let body = read_body(successful(answer)?, LONGEST_ANSWER).await?;
    let body = body.context("the answer is too long")?;
    let machine = serde_json::from_slice(&body).context("the answer is not JSON")?;
    Ok(read(&machine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SpawnFailure,
        test_server::ApiStandIn,
        tests::{CLOUDS, cloud_at, rest_clouds, sample_bootstrap, sample_request},
    };
    use neargpu_protocol::ProviderKind;
    use serde_json::json;
    use std::time::Duration;
    use tokio::time::timeout;

    /// How EC2 describes an instance. `more` is further XML about it.
    fn instance(state: &str, more: &str) -> String {
        format!(
            "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
             <instanceId>machine-1</instanceId><instanceState><code>0</code><name>{state}</name>\
             </instanceState>{more}</item></instancesSet></item></reservationSet>\
             </DescribeInstancesResponse>"
        )
    }

    /// How a provider says that a machine is in this state.
    fn machine(kind: &ProviderKind, state: &str) -> String {
        match kind {
            ProviderKind::AwsEc2 => instance(state, ""),
            ProviderKind::Akash => {
                json!({ "data": { "deployment": { "state": state } } }).to_string()
            }
            ProviderKind::Openstack => json!({ "server": { "status": state } }).to_string(),
            _ => json!({ "id": "machine-1", "status": state }).to_string(),
        }
    }

    /// What the driver makes of an answer.
    async fn reported(kind: &ProviderKind, status: &str, body: &str) -> Result<InstanceStatus> {
        let api = ApiStandIn::answering(status, body).await;
        let (provider, machine) = cloud_at(kind, &api.url).await;
        provider.status(&machine).await
    }

    #[tokio::test]
    async fn every_driver_tells_whether_a_machine_has_ended() {
        use InstanceState::*;
        let states = |kind| match kind {
            ProviderKind::AwsEc2 => vec![
                (Pending, vec!["pending"]),
                (Running, vec!["running"]),
                (
                    Terminated,
                    vec!["shutting-down", "terminated", "stopping", "stopped"],
                ),
            ],
            ProviderKind::Runpod => vec![
                (Pending, vec!["PROVISIONING", "STARTING"]),
                (Running, vec!["RUNNING"]),
                (Terminated, vec!["ERROR", "TERMINATED"]),
            ],
            ProviderKind::Akash => {
                vec![(Running, vec!["active"]), (Terminated, vec!["closed"])]
            }
            ProviderKind::Openstack => vec![
                (Pending, vec!["BUILD"]),
                (Running, vec!["ACTIVE"]),
                (Terminated, vec!["ERROR", "DELETED", "SHUTOFF"]),
            ],
            _ => vec![
                (Pending, vec!["PROVISIONING", "PENDING"]),
                (Running, vec!["ACTIVE", "RUNNING"]),
                (Terminated, vec!["TERMINATED", "STOPPED"]),
            ],
        };
        for kind in CLOUDS {
            let mut states = states(kind.clone());
            states.push((Unknown, vec!["resting", ""]));
            for (state, names) in states {
                for name in names {
                    let status = reported(&kind, "200 OK", &machine(&kind, name)).await;
                    assert_eq!(status.unwrap(), state.into(), "{kind:?}: {name}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_machine_that_the_provider_does_not_know_is_not_a_failure() {
        for kind in CLOUDS {
            let (status, body) = match kind {
                ProviderKind::AwsEc2 => (
                    "400 Bad Request",
                    "<Response><Errors><Error><Code>InvalidInstanceID.NotFound</Code>\
                     <Message>The instance ID does not exist</Message></Error></Errors></Response>",
                ),
                _ => ("404 Not Found", "<html>Nothing here</html>"),
            };
            let status = reported(&kind, status, body).await;
            assert_eq!(status.unwrap(), InstanceState::NotFound.into(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn no_other_answer_counts_as_the_end_of_a_machine() {
        let mut calls = Vec::new();
        for kind in CLOUDS {
            let ended = match kind {
                ProviderKind::AwsEc2 => "terminated",
                ProviderKind::Akash => "closed",
                ProviderKind::Openstack => "DELETED",
                _ => "TERMINATED",
            };
            let ended = machine(&kind, ended);
            for (status, body) in [
                // Not even with a body that would say so
                ("400 Bad Request", ended.as_str()),
                ("401 Unauthorized", &ended),
                ("429 Too Many Requests", &ended),
                ("500 Internal Server Error", &ended),
                ("503 Service Unavailable", ""),
                ("304 Not Modified", ""),
                ("200 OK", ""),
                ("200 OK", "It has ended."),
                ("200 OK", &ended[..ended.len() / 2]),
                ("200 OK", "{}"),
                ("200 OK", "[]"),
                ("200 OK", "null"),
                (
                    "200 OK",
                    r#"{"data":[],"server":"DELETED","status":["TERMINATED"]}"#,
                ),
                ("200 OK", "<DescribeInstancesResponse/>"),
            ] {
                let (kind, body) = (kind.clone(), body.to_string());
                calls.push(tokio::spawn(async move {
                    let reported = reported(&kind, status, &body).await;
                    let said = format!("{kind:?}: {status}: {body}: {reported:?}");
                    let state = reported.map_or(InstanceState::Unknown, |status| status.state);
                    assert_eq!(state, InstanceState::Unknown, "{said}");
                }));
            }
        }
        for call in calls {
            call.await.unwrap();
        }
    }

    #[tokio::test]
    async fn the_provider_can_say_why_a_machine_is_in_its_state() {
        let reason = |text: &str| {
            let reason =
                format!("<stateReason><code>Any</code><message>{text}</message></stateReason>");
            instance("terminated", &reason)
        };
        let server = |fault| json!({ "server": { "status": "ERROR", "fault": fault } }).to_string();
        let volumes = "Client.VolumeLimitExceeded: Volume limit exceeded";
        let no_host = "No valid host was found. There are not enough hosts available.";
        for (kind, body, expected) in [
            (ProviderKind::AwsEc2, reason(volumes), Some(volumes)),
            (ProviderKind::AwsEc2, instance("terminated", ""), None),
            (
                ProviderKind::Openstack,
                server(json!({ "code": 500, "message": no_host })),
                Some(no_host),
            ),
            (
                ProviderKind::Openstack,
                server(json!({ "code": 500 })),
                None,
            ),
        ] {
            let status = reported(&kind, "200 OK", &body).await.unwrap();
            assert_eq!(status.state, InstanceState::Terminated, "{kind:?}: {body}");
            assert_eq!(status.message.as_deref(), expected, "{kind:?}: {body}");
        }
    }

    #[tokio::test]
    async fn nothing_is_repeated_of_an_order_in_the_answer() {
        let order = serde_json::to_string(&sample_bootstrap()).unwrap();
        let pod = json!({
            "id": "machine-1",
            "status": "EXITED",
            "restarts": { "policy": "ON_FAILURE", "max": 3, "count": 3, "lastExitCode": 1 },
            "env": { "WORKER_USE_TUNNEL": "1", "WORKER_BOOTSTRAP_JSON": order },
        })
        .to_string();
        for kind in CLOUDS {
            for (status, body) in [
                ("200 OK", pod.clone()),
                ("200 OK", pod[..pod.len() - 1].to_string()),
                ("200 OK", pod.replace("\"EXITED\"", &order)),
                ("200 OK", order.clone()),
                ("200 OK", format!("{order}{order}")),
                ("404 Not Found", pod.clone()),
                ("400 Bad Request", pod.clone()),
            ] {
                let said = match reported(&kind, status, &body).await {
                    Ok(status) => format!("{status:?}"),
                    Err(err) => format!("{err:#} {err:?}"),
                };
                for secret in ["r2-id", "r2-secret", "join-uuid-1234", "cluster-tok-xyz"] {
                    assert!(order.contains(secret), "{secret}");
                    assert!(!said.contains(secret), "{kind:?}: {status}: {said}");
                }
            }
        }
    }

    #[tokio::test]
    async fn an_answer_is_read_only_up_to_a_limit() {
        // AWS's library reads the answers itself
        for kind in rest_clouds() {
            for goes_on in [true, false] {
                let api = ApiStandIn::without_an_end("200 OK", goes_on).await;
                let (provider, machine) = cloud_at(&kind, &api.url).await;
                let status = timeout(Duration::from_secs(10), provider.status(&machine)).await;
                assert!(status.expect("it goes on reading").is_err(), "{kind:?}");

                let order = sample_request();
                let created = timeout(Duration::from_secs(15), provider.spawn(&order)).await;
                let error = created.expect("it goes on reading").unwrap_err();
                assert_eq!(error.failure, SpawnFailure::NoClearAnswer, "{kind:?}");
            }
        }
        for (length, read) in [(1_000_000, true), (1_100_000, false)] {
            let pod = json!({ "status": "RUNNING", "name": "x".repeat(length) }).to_string();
            let status = reported(&ProviderKind::Runpod, "200 OK", &pod).await;
            assert_eq!(status.is_ok(), read, "{length}");
        }
    }
}
