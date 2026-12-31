use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use flume::Sender;
#[cfg(feature = "ordered-shutdown")]
use futures_util::FutureExt;
use tokio::sync::{Notify, futures::Notified};

use crate::operations::OperationRegistry;
use crate::{Admission, DeliveryStatus, Error, ErrorKind, OperationId, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecycleState {
    Running = 0,
    Closing = 1,
    Closed = 2,
    Failed = 3,
}

impl LifecycleState {
    const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::Closing,
            2 => Self::Closed,
            _ => Self::Failed,
        }
    }
}

/// One coherent snapshot of a committed shutdown transaction.
#[derive(Clone)]
enum ShutdownRecord {
    Running,
    Graceful { operation_id: OperationId },
    Ordered,
    Immediate { operation_id: Option<OperationId> },
    Closed { outcome: ClosedOutcome },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImmediateAdmission {
    StartClosing,
    EscalateGraceful,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollErrorAction {
    Reconnect,
    Fail,
    CompleteImmediateClose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClosedOutcome {
    Graceful,
    Immediate,
    Ordered,
}

struct OrderedOperation {
    completion: crate::CompletionHandle,
    admission_context: crate::ErrorContext,
    sequence: u64,
    deadline: Option<std::time::Instant>,
    #[cfg(feature = "ordered-shutdown")]
    notice: Option<futures_util::future::Shared<crate::ordered::OrderedNotice>>,
    result: Option<Result<crate::Completion>>,
}

pub struct ShutdownCoordinator {
    lifecycle: AtomicU8,
    phase: AtomicU8,
    record: Mutex<ShutdownRecord>,
    payload: Mutex<Option<crate::DisconnectProtocolOptions>>,
    operations: OperationRegistry,
    immediate_tx: Sender<()>,
    progress: Notify,
    graceful_deadline: Mutex<Option<std::time::Instant>>,
    ordered: Mutex<Option<OrderedOperation>>,
}

impl ShutdownCoordinator {
    pub(crate) fn new(operations: OperationRegistry, immediate_tx: Sender<()>) -> Arc<Self> {
        Arc::new(Self {
            lifecycle: AtomicU8::new(LifecycleState::Running as u8),
            phase: AtomicU8::new(0),
            record: Mutex::new(ShutdownRecord::Running),
            payload: Mutex::new(None),
            operations,
            immediate_tx,
            progress: Notify::new(),
            graceful_deadline: Mutex::new(None),
            ordered: Mutex::new(None),
        })
    }

    pub(crate) fn state(&self) -> LifecycleState {
        LifecycleState::from_u8(self.lifecycle.load(Ordering::Acquire))
    }

    pub(crate) fn check_payload(&self, payload: &crate::DisconnectProtocolOptions) -> Result<()> {
        if self
            .payload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|first| first != payload)
        {
            return Err(Error::new(
                ErrorKind::Shutdown,
                "disconnect payload conflicts with the first admitted close",
            )
            .with_delivery(DeliveryStatus::NotAdmitted));
        }
        Ok(())
    }

    pub(crate) fn commit_payload(&self, payload: crate::DisconnectProtocolOptions) {
        self.payload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(payload);
    }

    pub(crate) fn payload(&self) -> crate::DisconnectProtocolOptions {
        self.payload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default()
    }

    pub(crate) fn require_running(&self) -> Result<()> {
        if self.state() == LifecycleState::Running {
            Ok(())
        } else {
            Err(
                Error::new(ErrorKind::Shutdown, "client is closing or closed")
                    .with_delivery(DeliveryStatus::NotAdmitted),
            )
        }
    }

    pub(crate) fn transition_to_closing(&self) -> Result<()> {
        self.lifecycle
            .compare_exchange(
                LifecycleState::Running as u8,
                LifecycleState::Closing as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| self.progress.notify_waiters())
            .map_err(|_| {
                Error::new(ErrorKind::Shutdown, "client is already closing or closed")
                    .with_delivery(DeliveryStatus::NotAdmitted)
            })
    }

    pub(crate) fn restore_running(&self) {
        _ = self.lifecycle.compare_exchange(
            LifecycleState::Closing as u8,
            LifecycleState::Running as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn graceful_admission_allowed(&self) -> bool {
        matches!(
            &*self
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ShutdownRecord::Running
        )
    }

    pub(crate) fn immediate_admission(&self) -> Option<ImmediateAdmission> {
        match &*self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            ShutdownRecord::Running => Some(ImmediateAdmission::StartClosing),
            ShutdownRecord::Graceful { .. } | ShutdownRecord::Ordered => {
                Some(ImmediateAdmission::EscalateGraceful)
            }
            ShutdownRecord::Immediate { .. }
            | ShutdownRecord::Closed { .. }
            | ShutdownRecord::Failed => None,
        }
    }

    pub(crate) fn commit_graceful(&self, admission: &Admission) {
        *self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ShutdownRecord::Graceful {
            operation_id: admission.operation_id,
        };
        self.phase.store(1, Ordering::Release);
    }

    pub(crate) fn set_graceful_timeout(&self, timeout: Option<std::time::Duration>) {
        *self
            .graceful_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            timeout.and_then(|timeout| std::time::Instant::now().checked_add(timeout));
        self.progress.notify_waiters();
    }

    /// The protocol loop may be awaiting a host store or connection future and
    /// cannot observe its queued DISCONNECT. Enforce the admitted deadline at
    /// the wrapper boundary as well, without cancelling and resuming that poll.
    pub(crate) async fn wait_graceful_timeout(&self) {
        loop {
            let changed = self.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let deadline = *self
                .graceful_deadline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = &mut changed => continue,
                    () = tokio::time::sleep_until(deadline.into()) => {}
                }
                if self.timeout_graceful(
                    Error::new(ErrorKind::Timeout, "graceful shutdown timed out")
                        .with_delivery(DeliveryStatus::Ambiguous),
                ) {
                    return;
                }
                // Another terminal transition won. Its driver path owns
                // reconciliation; the expired deadline must not spin.
                std::future::pending::<()>().await;
            } else {
                changed.await;
            }
        }
    }

    pub(crate) fn commit_immediate(&self, admission: Option<&Admission>) {
        let mut record = self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::mem::replace(
            &mut *record,
            ShutdownRecord::Immediate {
                operation_id: admission.map(|value| value.operation_id),
            },
        );
        drop(record);
        if let ShutdownRecord::Graceful { operation_id } = previous {
            self.operations.complete(
                operation_id,
                Err(Error::new(
                    ErrorKind::Shutdown,
                    "the requested graceful shutdown was escalated to immediate shutdown",
                )
                .with_delivery(DeliveryStatus::Ambiguous)),
            );
        }
        if matches!(previous, ShutdownRecord::Ordered) {
            self.finish_ordered(Err(Error::new(
                ErrorKind::Shutdown,
                "ordered shutdown superseded by immediate close",
            )
            .with_ordered_failure(crate::OrderedDisconnectFailure::SupersededByImmediate)
            .with_delivery(DeliveryStatus::Ambiguous)));
        }
        self.phase.store(2, Ordering::Release);
        self.progress.notify_waiters();
        _ = self.immediate_tx.send(());
    }

    pub(crate) fn timeout_graceful(&self, error: Error) -> bool {
        let operation_id = {
            let mut record = self
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ShutdownRecord::Graceful { operation_id } = *record else {
                return false;
            };
            *record = ShutdownRecord::Immediate { operation_id: None };
            operation_id
        };
        self.operations.complete(operation_id, Err(error));
        self.phase.store(2, Ordering::Release);
        self.progress.notify_waiters();
        _ = self.immediate_tx.send(());
        true
    }

    pub(crate) async fn wait_retry_shutdown(&self) {
        loop {
            let changed = self.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.poll_error_action() != PollErrorAction::Reconnect {
                return;
            }
            changed.await;
        }
    }

    pub(crate) fn poll_error_action(&self) -> PollErrorAction {
        self.reconnect_action(false)
    }

    // The admission gate may already be held by a caller dropping a payload.
    // The committed record excludes tentative Closing transitions that can
    // still roll back. Recovery precludes retries during ordered shutdown.
    pub(crate) fn retry_reply_allowed(&self, recovering: impl FnOnce() -> bool) -> bool {
        match *self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            ShutdownRecord::Running => true,
            ShutdownRecord::Ordered => !recovering() && !self.ordered_cleanup_required(),
            ShutdownRecord::Graceful { .. }
            | ShutdownRecord::Immediate { .. }
            | ShutdownRecord::Closed { .. }
            | ShutdownRecord::Failed => false,
        }
    }

    pub(crate) fn reconnect_action(&self, initial_cycle: bool) -> PollErrorAction {
        match &*self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            ShutdownRecord::Running | ShutdownRecord::Ordered => PollErrorAction::Reconnect,
            // Graceful close drains admitted work through the initial connection,
            // but never starts another cycle after a connection failure.
            ShutdownRecord::Graceful { .. } if initial_cycle => PollErrorAction::Reconnect,
            ShutdownRecord::Graceful { .. }
            | ShutdownRecord::Closed { .. }
            | ShutdownRecord::Failed => PollErrorAction::Fail,
            ShutdownRecord::Immediate { .. } => PollErrorAction::CompleteImmediateClose,
        }
    }

    pub(crate) fn should_drain_admitted_work(&self) -> bool {
        matches!(
            &*self
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ShutdownRecord::Graceful { .. } | ShutdownRecord::Ordered
        )
    }

    pub(crate) fn immediate_requested(&self) -> bool {
        self.phase.load(Ordering::Acquire) == 2
    }

    pub(crate) fn reconcile_closed(&self) -> ClosedOutcome {
        let (outcome, operation) = {
            let mut record = self
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (outcome, operation) = match &*record {
                ShutdownRecord::Graceful { operation_id } => (
                    ClosedOutcome::Graceful,
                    Some((*operation_id, crate::Completion::GracefulShutdown)),
                ),
                ShutdownRecord::Ordered => (ClosedOutcome::Ordered, None),
                ShutdownRecord::Immediate { operation_id } => (
                    ClosedOutcome::Immediate,
                    operation_id.map(|id| (id, crate::Completion::ImmediateShutdown)),
                ),
                ShutdownRecord::Running => (ClosedOutcome::Immediate, None),
                ShutdownRecord::Closed { outcome } => return *outcome,
                ShutdownRecord::Failed => return ClosedOutcome::Immediate,
            };
            *record = ShutdownRecord::Closed { outcome };
            drop(record);
            (outcome, operation)
        };
        if let Some((operation_id, completion)) = operation {
            self.operations.complete(operation_id, Ok(completion));
        }
        self.lifecycle
            .store(LifecycleState::Closed as u8, Ordering::Release);
        self.progress.notify_waiters();
        outcome
    }

    pub(crate) fn reconcile_failed(&self, error: Error) {
        let operation_id = {
            let mut record = self
                .record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let operation_id = match &*record {
                ShutdownRecord::Graceful { operation_id } => Some(*operation_id),
                ShutdownRecord::Immediate { operation_id } => *operation_id,
                ShutdownRecord::Running | ShutdownRecord::Ordered => None,
                ShutdownRecord::Closed { .. } | ShutdownRecord::Failed => return,
            };
            *record = ShutdownRecord::Failed;
            operation_id
        };
        if let Some(operation_id) = operation_id {
            self.operations.complete(operation_id, Err(error));
        }
        self.lifecycle
            .store(LifecycleState::Failed as u8, Ordering::Release);
        self.progress.notify_waiters();
    }

    pub(crate) fn commit_ordered(
        &self,
        admission: &Admission,
        native: crate::ordered::OrderedAdmission,
        admission_context: crate::ErrorContext,
    ) {
        *self
            .ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(OrderedOperation {
            completion: admission.completion.clone(),
            admission_context,
            sequence: native.sequence,
            deadline: native.deadline,
            #[cfg(feature = "ordered-shutdown")]
            notice: Some(native.notice.shared()),
            result: None,
        });
        *self
            .record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ShutdownRecord::Ordered;
        self.phase.store(3, Ordering::Release);
        self.progress.notify_waiters();
    }

    pub(crate) fn has_ordered(&self) -> bool {
        self.ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(crate) fn ordered_completion(&self) -> Option<crate::CompletionHandle> {
        self.ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|ordered| ordered.completion.clone())
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) fn ordered_result(&self) -> Option<Result<crate::Completion>> {
        self.ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|ordered| ordered.result.clone())
    }

    pub(crate) fn ordered_cleanup_required(&self) -> bool {
        // A resolved fence no longer needs a timer, but terminal checkpoint
        // cleanup may still be running. Neither state permits another retry.
        self.ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|ordered| {
                ordered.result.is_some()
                    || ordered
                        .deadline
                        .is_some_and(|deadline| deadline <= std::time::Instant::now())
            })
    }

    #[cfg(feature = "ordered-shutdown")]
    fn ordered_deadline(&self) -> Option<std::time::Instant> {
        self.ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|ordered| ordered.result.is_none())
            .and_then(|ordered| ordered.deadline)
    }

    pub(crate) fn finish_ordered(&self, result: Result<crate::Completion>) {
        let mut guard = self
            .ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ordered) = guard.as_mut() else {
            return;
        };
        if ordered.result.is_some() {
            return;
        }
        // Preserve an already-ready native result even if explicit abort races its observer.
        #[cfg(feature = "ordered-shutdown")]
        let result = ordered
            .notice
            .as_ref()
            .and_then(|notice| notice.clone().now_or_never())
            .map_or(result, |native| {
                native.map(|()| crate::Completion::OrderedShutdown)
            });
        // Cache the same contextualized result exposed to all operation observers.
        let operation = ordered.completion.operation_id();
        let result = result.map_err(|error| {
            error
                .with_context(ordered.admission_context)
                .with_operation(operation)
        });
        ordered.result = Some(result.clone());
        #[cfg(feature = "ordered-shutdown")]
        {
            ordered.notice = None;
        }
        drop(guard);
        self.operations.complete(operation, result);
        self.progress.notify_waiters();
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn observe_ordered(&self) {
        let notice = loop {
            let changed = self.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let notice = self
                .ordered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|ordered| ordered.notice.clone());
            if let Some(notice) = notice {
                break notice;
            }
            if self.ordered_result().is_some() {
                return;
            }
            changed.await;
        };
        self.finish_ordered(notice.await.map(|()| crate::Completion::OrderedShutdown));
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn wait_ordered_abort(&self) {
        loop {
            let changed = self.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.immediate_requested() && self.has_ordered() {
                return;
            }
            changed.await;
        }
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn wait_ordered_deadline(&self) {
        loop {
            let changed = self.progress.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(deadline) = self.ordered_deadline() {
                tokio::select! {
                    () = &mut changed => {},
                    () = tokio::time::sleep_until(deadline.into()) => return,
                }
            } else {
                changed.await;
            }
        }
    }

    pub(crate) fn ordered_diagnostics(&self, snapshot: &mut crate::DiagnosticsSnapshot) {
        let admission = self
            .ordered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|ordered| (ordered.sequence, ordered.deadline, ordered.result.clone()));
        let Some((sequence, deadline, result)) = admission else {
            return;
        };
        let diagnostics = snapshot.ordered_shutdown.get_or_insert_with(|| {
            Box::new(crate::OrderedShutdownDiagnostics {
                phase: crate::OrderedShutdownPhase::Approaching,
                fence_sequence: None,
                remaining_at_capture: None,
                local_queued_publishes: None,
                captured_at: std::time::Instant::now(),
            })
        });
        // A synthesized admission/terminal observation has no fresh native queue count.
        if diagnostics.fence_sequence.is_none() || result.is_some() {
            diagnostics.captured_at = std::time::Instant::now();
            diagnostics.fence_sequence = Some(sequence);
            diagnostics.local_queued_publishes = None;
            diagnostics.remaining_at_capture = deadline
                .map(|deadline| deadline.saturating_duration_since(diagnostics.captured_at));
            diagnostics.phase = match result {
                Some(Ok(_)) => crate::OrderedShutdownPhase::Completed,
                Some(Err(error))
                    if error.ordered_disconnect_failure()
                        == Some(crate::OrderedDisconnectFailure::Timeout) =>
                {
                    crate::OrderedShutdownPhase::TimedOut
                }
                Some(Err(_)) => crate::OrderedShutdownPhase::Failed,
                None => crate::OrderedShutdownPhase::Approaching,
            };
        }
    }

    pub(crate) fn notify_progress(&self) {
        self.progress.notify_waiters();
    }

    pub(crate) fn notified(&self) -> Notified<'_> {
        self.progress.notified()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinator() -> (Arc<ShutdownCoordinator>, OperationRegistry) {
        let (operations, _) = OperationRegistry::new(1);
        let (immediate_tx, _) = flume::unbounded();
        (
            ShutdownCoordinator::new(operations.clone(), immediate_tx),
            operations,
        )
    }

    #[cfg(feature = "ordered-shutdown")]
    #[test]
    fn retry_replies_require_an_unresolved_ordered_fence_without_active_recovery() {
        let (shutdown, operations) = coordinator();
        let admission = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        shutdown.commit_ordered(
            &admission,
            crate::ordered::OrderedAdmission {
                sequence: 1,
                deadline: None,
                notice: Box::pin(std::future::pending()),
            },
            crate::ErrorContext::default(),
        );
        assert!(shutdown.retry_reply_allowed(|| false));
        assert!(!shutdown.retry_reply_allowed(|| true));
        shutdown.finish_ordered(Ok(crate::Completion::OrderedShutdown));
        assert!(!shutdown.retry_reply_allowed(|| false));
    }

    #[cfg(feature = "ordered-shutdown")]
    #[test]
    fn immediate_abort_preserves_a_native_result_ready_before_its_observer_runs() {
        for result in [
            Ok(()),
            Err(Error::new(ErrorKind::Timeout, "native timeout")
                .with_ordered_failure(crate::OrderedDisconnectFailure::Timeout)),
        ] {
            let (shutdown, operations) = coordinator();
            let admission = operations.allocate().unwrap();
            shutdown.transition_to_closing().unwrap();
            shutdown.commit_ordered(
                &admission,
                crate::ordered::OrderedAdmission {
                    sequence: 42,
                    deadline: None,
                    notice: Box::pin(futures_util::future::ready(result.clone())),
                },
                crate::ErrorContext::default(),
            );
            // No observe_ordered future has been polled yet.
            shutdown.commit_immediate(None);
            let observed = admission.completion.wait_timeout(std::time::Duration::ZERO);
            match result {
                Ok(()) => assert_eq!(observed.unwrap(), crate::Completion::OrderedShutdown),
                Err(error) => assert_eq!(
                    observed.unwrap_err().ordered_disconnect_failure(),
                    error.ordered_disconnect_failure()
                ),
            }
        }
    }

    #[cfg(feature = "ordered-shutdown")]
    #[test]
    fn ordered_results_retain_admission_context_without_replacing_failure_context() {
        for native_ready in [false, true] {
            for specific in [false, true] {
                let (shutdown, operations) = coordinator();
                let admission = operations.allocate().unwrap();
                let context = crate::ErrorContext {
                    protocol: Some(crate::ProtocolVersion::V4),
                    phase: Some(crate::ConnectionPhase::Established),
                    generation: Some(7),
                    operation_id: None,
                };
                let failure_context = crate::ErrorContext {
                    phase: specific.then_some(crate::ConnectionPhase::Attempt),
                    generation: specific.then_some(8),
                    ..Default::default()
                };
                let error = Error::new(ErrorKind::Protocol, "ordered failure")
                    .with_context(failure_context)
                    .with_ordered_failure(crate::OrderedDisconnectFailure::Protocol);
                let notice: crate::ordered::OrderedNotice = if native_ready {
                    Box::pin(futures_util::future::ready(Err(error.clone())))
                } else {
                    Box::pin(std::future::pending())
                };
                shutdown.transition_to_closing().unwrap();
                shutdown.commit_ordered(
                    &admission,
                    crate::ordered::OrderedAdmission {
                        sequence: 42,
                        deadline: None,
                        notice,
                    },
                    context,
                );
                shutdown.finish_ordered(if native_ready {
                    Err(Error::new(
                        ErrorKind::Internal,
                        "fallback must not replace native result",
                    ))
                } else {
                    Err(error)
                });
                let expected = crate::ErrorContext {
                    phase: failure_context.phase.or(context.phase),
                    generation: failure_context.generation.or(context.generation),
                    operation_id: Some(admission.operation_id),
                    ..context
                };
                assert_eq!(
                    shutdown.ordered_result().unwrap().unwrap_err().context(),
                    expected
                );
                let observed = admission.completion.wait().unwrap_err();
                assert_eq!(observed.context(), expected);
                assert_eq!(
                    observed.ordered_disconnect_failure(),
                    Some(crate::OrderedDisconnectFailure::Protocol)
                );
                shutdown.finish_ordered(Err(Error::new(ErrorKind::Timeout, "later failure")));
                assert_eq!(
                    shutdown.ordered_result().unwrap().unwrap_err().context(),
                    expected
                );
            }
        }
    }

    #[tokio::test]
    async fn graceful_reconciliation_resolves_once_and_notifies_waiters() {
        let (shutdown, operations) = coordinator();
        let admission = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        // Tentative admission can still roll back, even during recovery.
        assert!(shutdown.retry_reply_allowed(|| true));
        shutdown.commit_graceful(&admission);
        assert!(!shutdown.retry_reply_allowed(|| false));
        assert!(shutdown.should_drain_admitted_work());
        assert_eq!(shutdown.poll_error_action(), PollErrorAction::Fail);
        assert_eq!(shutdown.reconnect_action(true), PollErrorAction::Reconnect);

        let progress = shutdown.notified();
        tokio::pin!(progress);
        progress.as_mut().enable();
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Graceful);
        tokio::time::timeout(std::time::Duration::ZERO, progress)
            .await
            .unwrap();

        assert_eq!(
            admission.completion.wait().unwrap(),
            crate::Completion::GracefulShutdown
        );
        assert_eq!(shutdown.state(), LifecycleState::Closed);
        assert_eq!(shutdown.reconnect_action(true), PollErrorAction::Fail);
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Graceful);
        assert_eq!(
            admission.completion.wait().unwrap(),
            crate::Completion::GracefulShutdown
        );
        assert!(shutdown.transition_to_closing().is_err());
    }

    #[test]
    fn failed_shutdown_never_allows_an_initial_connection() {
        let (shutdown, _) = coordinator();
        shutdown.reconcile_failed(Error::new(ErrorKind::Internal, "driver failed"));
        assert_eq!(shutdown.reconnect_action(true), PollErrorAction::Fail);
        assert_eq!(shutdown.poll_error_action(), PollErrorAction::Fail);
    }

    #[test]
    fn immediate_reconciliation_resolves_the_committed_operation() {
        let (shutdown, operations) = coordinator();
        let admission = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        shutdown.commit_immediate(Some(&admission));

        assert!(shutdown.immediate_requested());
        assert_eq!(
            shutdown.reconnect_action(true),
            PollErrorAction::CompleteImmediateClose
        );
        assert!(!shutdown.should_drain_admitted_work());
        assert_eq!(
            shutdown.poll_error_action(),
            PollErrorAction::CompleteImmediateClose
        );
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Immediate);
        assert_eq!(
            admission.completion.wait().unwrap(),
            crate::Completion::ImmediateShutdown
        );
    }

    #[test]
    fn graceful_timeout_fails_the_operation_and_reconciles_as_immediate() {
        let (shutdown, operations) = coordinator();
        let admission = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        shutdown.commit_graceful(&admission);
        let error = Error::new(ErrorKind::Timeout, "graceful shutdown timed out")
            .with_delivery(DeliveryStatus::Ambiguous);

        assert!(shutdown.timeout_graceful(error));
        assert!(shutdown.immediate_requested());
        assert!(!shutdown.should_drain_admitted_work());
        assert_eq!(
            admission.completion.wait().unwrap_err().kind(),
            ErrorKind::Timeout
        );
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Immediate);
        assert_eq!(shutdown.state(), LifecycleState::Closed);
    }

    #[test]
    fn immediate_escalation_supersedes_graceful_reconciliation() {
        let (shutdown, operations) = coordinator();
        let graceful = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        shutdown.commit_graceful(&graceful);
        let immediate = operations.allocate().unwrap();

        shutdown.commit_immediate(Some(&immediate));

        let graceful_error = graceful.completion.wait().unwrap_err();
        assert_eq!(graceful_error.kind(), ErrorKind::Shutdown);
        assert_eq!(graceful_error.delivery_status(), DeliveryStatus::Ambiguous);
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Immediate);
        assert_eq!(
            immediate.completion.wait().unwrap(),
            crate::Completion::ImmediateShutdown
        );
    }

    #[test]
    fn failed_reconciliation_fails_the_shutdown_operation_once() {
        let (shutdown, operations) = coordinator();
        let admission = operations.allocate().unwrap();
        shutdown.transition_to_closing().unwrap();
        shutdown.commit_graceful(&admission);
        let error = Error::new(ErrorKind::Network, "connection failed")
            .with_delivery(DeliveryStatus::Ambiguous);

        shutdown.reconcile_failed(error);
        shutdown.reconcile_failed(Error::new(ErrorKind::Internal, "duplicate failure"));

        let result = admission.completion.wait().unwrap_err();
        assert_eq!(result.kind(), ErrorKind::Network);
        assert_eq!(shutdown.state(), LifecycleState::Failed);
        assert_eq!(shutdown.reconcile_closed(), ClosedOutcome::Immediate);
        assert_eq!(shutdown.state(), LifecycleState::Failed);
    }
}
