use isoplane_contracts::identity::RegistrationId;
use isoplane_contracts::observation::{ExecutionEvent, ExecutionPhase, ExecutionWork};
use isoplane_contracts::outcome::{BudgetEnd, TerminalReason};
use std::collections::{HashSet, VecDeque};

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct MetricsSnapshot {
    pub http_received: u64,
    pub http_admitted: u64,
    pub http_refused: u64,
    pub http_delivered: u64,
    pub http_cancelled: u64,
    pub http_body_errors: u64,
    pub accepted: u64,
    pub refused: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub budget_exits: u64,
    pub killed: u64,
    pub incomplete: u64,
    pub dropped: u64,
}

type Key = (RegistrationId, ExecutionWork);

/// Completion is single-use at the producer. Suppress duplicate intake
/// within a bounded history too, without retaining an application label.
pub(super) struct Outcomes {
    history: VecDeque<Key>,
    recent: HashSet<Key>,
    limit: usize,
}

impl Outcomes {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            history: VecDeque::new(),
            recent: HashSet::new(),
            limit,
        }
    }

    pub(super) fn add(&mut self, event: ExecutionEvent, totals: &mut MetricsSnapshot) {
        use isoplane_contracts::observation::{DeliveryOutcome, HttpPhase};
        let event = match event {
            ExecutionEvent::Work(work) => work,
            ExecutionEvent::Http(http) => {
                let count = match http.phase {
                    HttpPhase::Received => &mut totals.http_received,
                    HttpPhase::Admission { accepted: true } => &mut totals.http_admitted,
                    HttpPhase::Admission { accepted: false } => &mut totals.http_refused,
                    HttpPhase::Delivery {
                        outcome: DeliveryOutcome::Complete,
                        ..
                    } => &mut totals.http_delivered,
                    HttpPhase::Delivery {
                        outcome: DeliveryOutcome::BodyError,
                        ..
                    } => &mut totals.http_body_errors,
                    HttpPhase::Delivery {
                        outcome: DeliveryOutcome::Cancelled,
                        ..
                    } => &mut totals.http_cancelled,
                };
                *count = count.saturating_add(1);
                return;
            }
        };
        let counter = match event.phase {
            ExecutionPhase::Admission {
                decision: Ok(()), ..
            } => &mut totals.accepted,
            ExecutionPhase::Admission {
                decision: Err(_), ..
            } => &mut totals.refused,
            ExecutionPhase::Terminal(measurement) => {
                let key = (event.registration, measurement.work);
                if !self.recent.insert(key) {
                    return;
                }
                self.history.push_back(key);
                if self.history.len() > self.limit {
                    if let Some(old) = self.history.pop_front() {
                        self.recent.remove(&old);
                    }
                }
                if !measurement.complete() {
                    totals.incomplete = totals.incomplete.saturating_add(1);
                }
                match (measurement.budget, measurement.reason) {
                    (Some(BudgetEnd::Exited), _) | (_, TerminalReason::BudgetExit) => {
                        &mut totals.budget_exits
                    }
                    (Some(BudgetEnd::Killed), _)
                    | (_, TerminalReason::CancellationGraceExpired) => &mut totals.killed,
                    (_, TerminalReason::Success) => &mut totals.succeeded,
                    (_, TerminalReason::RequestCancelled | TerminalReason::BackgroundCancelled) => {
                        &mut totals.cancelled
                    }
                    _ => &mut totals.failed,
                }
            }
        };
        *counter = counter.saturating_add(1);
    }
}
