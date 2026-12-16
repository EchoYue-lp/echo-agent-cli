//! Canonical wait admission and original-owner outcome observation, without answer bodies.

use super::{HitlRequestIdentity, HitlRequestKind};
use echo_agent::error::{AgentError, ReactError, Result};
use echo_agent::human_loop::{HumanLoopRequest, HumanLoopResponse};
use serde::{Deserialize, Serialize};

fn journal_scope(identity: &HitlRequestIdentity) -> Result<(&str, &str, &str)> {
    let scope = &identity.scope;
    let missing = || ReactError::Other("HITL outcome is missing its original journal scope".into());
    Ok((
        scope.workspace_id.as_deref().ok_or_else(missing)?,
        scope.conversation_id.as_deref().ok_or_else(missing)?,
        scope.root_turn_id.as_deref().ok_or_else(missing)?,
    ))
}

/// Notify live observers only after the canonical request/outcome commit.
pub(super) fn publish_committed_observation(
    log: &crate::chat_event_log::ChatEventLog,
    identity: &HitlRequestIdentity,
    envelope: &crate::chat_event_log::ChatEventEnvelope,
) {
    let delivery = log.deliver_projected_event_with_status(envelope, &[]);
    if delivery.had_live_sink && !delivery.all_succeeded {
        tracing::warn!(request_id=%identity.request_id,"persisted HITL observation live delivery failed");
    }
}

pub(super) fn observe_journal_outcome(
    log: &crate::chat_event_log::ChatEventLog,
    receipt: &crate::chat_event_log::HitlRequestReceipt,
    outcome: HitlRequestOutcome,
) -> Result<()> {
    // Missing original coordinates retain their old explicit error contract.
    // Once a response is chosen, a later storage failure is only observation.
    let identity = &receipt.identity;
    journal_scope(identity)?;
    match log.observe_hitl_outcome(receipt, Some(outcome)) {
        Ok(envelope) => publish_committed_observation(log, identity, &envelope),
        Err(error) => {
            tracing::warn!(%error,request_id=%identity.request_id,"HITL outcome was not recorded; original response is unchanged")
        }
    }
    Ok(())
}

pub(super) fn observe_journal_request(
    log: &crate::chat_event_log::ChatEventLog,
    identity: &HitlRequestIdentity,
    request: &HumanLoopRequest,
) -> Result<Option<crate::chat_event_log::HitlRequestAdmission>> {
    // Standalone embedding without full product journal coordinates keeps its
    // direct provider contract and does not claim a durable canonical wait.
    if journal_scope(identity).is_err() {
        return Ok(None);
    }
    log.admit_hitl_request(identity, request)
        .map(Some)
        .map_err(|error| ReactError::Other(format!("HITL journal persistence failed: {error}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum HitlRequestOutcome {
    Approved,
    Rejected,
    Cancelled,
    TimedOut,
    Answered,
    Unavailable,
}

/// Application observation alongside the unchanged framework response/error.
/// A cancellation button can therefore retain its original business semantics.
pub struct ObservedHumanLoopResult {
    response: Result<HumanLoopResponse>,
    outcome: HitlRequestOutcome,
}

impl ObservedHumanLoopResult {
    pub fn new(response: Result<HumanLoopResponse>, cancelled: bool) -> Self {
        let outcome = if cancelled {
            match response.as_ref() {
                Err(_) | Ok(HumanLoopResponse::Rejected { .. }) => HitlRequestOutcome::Cancelled,
                _ => HitlRequestOutcome::Unavailable,
            }
        } else {
            HitlRequestOutcome::from_result(&response)
        };
        Self { response, outcome }
    }

    pub fn into_parts(self) -> (Result<HumanLoopResponse>, HitlRequestOutcome) {
        (self.response, self.outcome)
    }
}

impl HitlRequestOutcome {
    pub fn from_result(result: &Result<HumanLoopResponse>) -> Self {
        match result {
            Ok(response) => Self::from_response(response),
            Err(ReactError::Agent(error)) if matches!(error.as_ref(), AgentError::Interrupted) => {
                Self::Cancelled
            }
            _ => Self::Unavailable,
        }
    }

    pub fn from_response(response: &HumanLoopResponse) -> Self {
        match response {
            HumanLoopResponse::Approved
            | HumanLoopResponse::ApprovedWithScope { .. }
            | HumanLoopResponse::ModifiedArgs { .. } => Self::Approved,
            HumanLoopResponse::Rejected { .. } => Self::Rejected,
            HumanLoopResponse::Timeout => Self::TimedOut,
            HumanLoopResponse::Text(_) | HumanLoopResponse::Selection { .. } => Self::Answered,
            _ => Self::Unavailable,
        }
    }

    pub fn matches_kind(self, kind: HitlRequestKind) -> bool {
        match self {
            Self::Approved => kind == HitlRequestKind::Approval,
            Self::Answered => kind != HitlRequestKind::Approval,
            _ => true,
        }
    }
}

/// One guard per actual request owner, never one per competing reply surface.
/// Dropping a losing provider is cleanup; dropping this owner cancels the request.
pub struct HitlOutcomeGuard<F: Fn(&HitlRequestIdentity, HitlRequestOutcome) -> Result<()>> {
    identity: HitlRequestIdentity,
    publish: F,
    finished: bool,
}

impl<F: Fn(&HitlRequestIdentity, HitlRequestOutcome) -> Result<()>> HitlOutcomeGuard<F> {
    pub fn new(identity: HitlRequestIdentity, publish: F) -> Self {
        Self {
            identity,
            publish,
            finished: false,
        }
    }

    pub fn finish(&mut self, outcome: HitlRequestOutcome) {
        if self.finished {
            return;
        }
        // Observation failure never changes the selected response, nor does
        // it turn a settled request into a cancellation during Drop.
        self.finished = true;
        if !outcome.matches_kind(self.identity.kind) {
            tracing::warn!(request_id=%self.identity.request_id, "HITL outcome conflicts with its original request");
            return;
        }
        if let Err(error) = (self.publish)(&self.identity, outcome) {
            tracing::warn!(%error, request_id=%self.identity.request_id, "HITL outcome observation failed; original response is unchanged");
        }
    }
}

impl<F: Fn(&HitlRequestIdentity, HitlRequestOutcome) -> Result<()>> Drop for HitlOutcomeGuard<F> {
    fn drop(&mut self) {
        if !self.finished
            && let Err(error) = (self.publish)(&self.identity, HitlRequestOutcome::Cancelled)
        {
            tracing::warn!(%error, request_id=%self.identity.request_id, "HITL cancellation outcome was not recorded");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn identity() -> HitlRequestIdentity {
        HitlRequestIdentity {
            request_id: "original".into(),
            response_target: "target".into(),
            scope: Default::default(),
            kind: HitlRequestKind::Approval,
        }
    }

    #[test]
    fn settlement_survives_cleanup_and_an_unsettled_owner_records_cancellation() -> Result<()> {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        for outcome in [Some(HitlRequestOutcome::Approved), None] {
            let events = recorded.clone();
            let mut guard = HitlOutcomeGuard::new(identity(), move |identity, outcome| {
                events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((identity.clone(), outcome));
                Ok(())
            });
            if let Some(outcome) = outcome {
                guard.finish(outcome);
            }
        }
        let events = recorded.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(
            *events,
            vec![
                (identity(), HitlRequestOutcome::Approved),
                (identity(), HitlRequestOutcome::Cancelled)
            ]
        );
        Ok(())
    }

    #[test]
    fn failed_persistence_does_not_publish_a_second_outcome() {
        let recorded = Mutex::new(Vec::new());
        {
            let mut guard = HitlOutcomeGuard::new(identity(), |_, outcome| {
                recorded
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(outcome);
                Err(ReactError::Other("original write failed".into()))
            });
            guard.finish(HitlRequestOutcome::Rejected);
        }
        assert_eq!(
            *recorded.lock().unwrap_or_else(|error| error.into_inner()),
            vec![HitlRequestOutcome::Rejected]
        );
    }
}
