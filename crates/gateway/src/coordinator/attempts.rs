//! What a start has tried in vain, for the client that waits for it and for the operator.

use super::ScaleToZeroCoordinator;
use neargpu_protocol::{ProviderKind, ProviderRecord};
use serde::Serialize;
use std::{fmt, time::Instant};

/// An attempt to start a worker that has led to none.
///
/// `{}` is for clients. `{:#}` is for the operator: it adds the details, such as what the provider says
/// about the account.
#[derive(Clone)]
pub(super) struct FailedAttempt {
    provider_id: String,
    provider_kind: ProviderKind,
    /// What was ordered, if the attempt has got that far
    instance_type: Option<String>,
    at: Instant,
    summary: String,
    details: String,
}

impl FailedAttempt {
    /// The error, too, has to keep its details for `{:#}`.
    pub(super) fn new(
        provider: &ProviderRecord,
        instance_type: Option<&str>,
        err: impl fmt::Display,
    ) -> Self {
        Self {
            provider_id: provider.id.clone(),
            provider_kind: provider.kind.clone(),
            instance_type: instance_type.map(str::to_string),
            at: Instant::now(),
            summary: format!("{err}"),
            details: format!("{err:#}"),
        }
    }
}

impl fmt::Display for FailedAttempt {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (id, kind) = (&self.provider_id, self.provider_kind.as_str());
        write!(f, "provider '{id}' ({kind})")?;
        if let Some(instance_type) = &self.instance_type {
            write!(f, ", '{instance_type}'")?;
        }
        let reason = if f.alternate() {
            &self.details
        } else {
            &self.summary
        };
        write!(f, ": {reason}")
    }
}

/// What the clients get to know about a start that has failed.
pub(super) fn for_clients(attempts: &[FailedAttempt]) -> String {
    let attempts: Vec<String> = attempts.iter().map(FailedAttempt::to_string).collect();
    let more = "The operator can find out more with `ngpu fleet`.".to_string();
    sentences(&[attempts.join("; "), more])
}

/// Puts sentences after each other. All but the last may or may not have their period already.
pub(super) fn sentences(sentences: &[String]) -> String {
    let (last, others) = sentences.split_last().expect("at least one sentence");
    let others = others.iter().map(|other| other.trim_end_matches('.'));
    let all: Vec<&str> = others.chain([last.as_str()]).collect();
    all.join(". ")
}

/// A failed attempt, as the fleet shows it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedAttemptSnapshot {
    pub model_id: String,
    pub provider_id: String,
    pub provider_kind: ProviderKind,
    /// Missing if no machine was ordered
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    pub ago_ms: u64,
    pub reason: String,
}

impl ScaleToZeroCoordinator {
    /// What has not worked at the last start of each model, even if the start has succeeded in the end.
    pub async fn failed_attempts(&self) -> Vec<FailedAttemptSnapshot> {
        let mut models: Vec<String> = self.slots.iter().map(|slot| slot.key().clone()).collect();
        models.sort();
        let mut shown = Vec::new();
        for model_id in models {
            let slot = self.slot_for(&model_id);
            let guard = slot.lock().await;
            shown.extend(
                guard
                    .failed_attempts
                    .iter()
                    .map(|attempt| FailedAttemptSnapshot {
                        model_id: model_id.clone(),
                        provider_id: attempt.provider_id.clone(),
                        provider_kind: attempt.provider_kind.clone(),
                        instance_type: attempt.instance_type.clone(),
                        ago_ms: attempt.at.elapsed().as_millis() as u64,
                        reason: attempt.details.clone(),
                    }),
            );
        }
        shown
    }
}
