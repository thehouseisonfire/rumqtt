use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flume::Sender;

use crate::acknowledgement::{AckReservation, AcknowledgementCoordinator};
use crate::backend::{AckKey, BackendClient, PreparedAck};
use crate::operations::OperationRegistry;
use crate::reconnect::{ReconnectPhase, RetryStep, ScheduleCommand};
use crate::shutdown::{ClosedOutcome, ImmediateAdmission, PollErrorAction, ShutdownCoordinator};
use crate::validation::protocol_option_error;
use crate::{
    AckToken, Admission, Command, ConnectionHandle, ConnectionResult, DeliveryStatus, Error,
    ErrorKind, LifecycleState, ProtocolVersion, PublishCommand, Result, SubscribeCommand,
    UnsubscribeCommand,
};

/// Serializes admission with connection invalidation and shutdown commitment.
#[cfg(feature = "ordered-shutdown")]
#[derive(Default)]
struct AdmissionGate(parking_lot::Mutex<()>);

#[cfg(not(feature = "ordered-shutdown"))]
#[derive(Default)]
struct AdmissionGate(Mutex<()>);

#[cfg(feature = "ordered-shutdown")]
type AdmissionGuard<'a> = parking_lot::MutexGuard<'a, ()>;
#[cfg(not(feature = "ordered-shutdown"))]
type AdmissionGuard<'a> = std::sync::MutexGuard<'a, ()>;

/// Keeps at most one admitted reauthentication outstanding, including before its
/// first AUTH reaches the driver. Dropping an unpolled/cancelled completion also
/// releases admission without retaining the client or its operation registry.
struct ReauthenticationAdmission(Arc<AtomicBool>);

impl Drop for ReauthenticationAdmission {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl AdmissionGate {
    #[cfg(feature = "ordered-shutdown")]
    fn lock(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.0.lock()
    }

    #[cfg(not(feature = "ordered-shutdown"))]
    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

pub struct Shared {
    #[cfg(feature = "readiness")]
    pub(crate) event_readiness: Arc<crate::readiness::Source>,
    pub(crate) logging: std::sync::OnceLock<crate::logging::ClientLogging>,
    pub(crate) logging_identity: AtomicU64,
    diagnostics: Mutex<Option<Arc<crate::NativeDiagnosticsSnapshot>>>,
    diagnostics_terminated: AtomicBool,
    pub(crate) reconnect: Arc<crate::reconnect::Controller>,
    error_context: Mutex<crate::ErrorContext>,
    configuration: Mutex<Option<Arc<crate::configuration_update::ConfigurationControl>>>,
    backend: BackendClient,
    recovery: Arc<rumqttc_core::session_recovery::SessionRecoveryGate>,
    recovery_operation: Mutex<Option<crate::OperationId>>,
    handle_count: AtomicUsize,
    admission_gate: AdmissionGate,
    pub(crate) pending: crate::pending_admission::Registry,
    admission_epoch: AtomicU64,
    acknowledgements: Arc<AcknowledgementCoordinator>,
    connection: ConnectionHandle,
    operations: OperationRegistry,
    shutdown: Arc<ShutdownCoordinator>,
    panic_tx: Sender<()>,
    session_expiry_zero: std::sync::atomic::AtomicBool,
    reauthentication_enabled: std::sync::atomic::AtomicBool,
    reauthentication_pending: Arc<AtomicBool>,
}

impl Shared {
    pub(crate) fn try_deferred(
        &self,
        epoch: u64,
        command: &Command,
        ack: &mut Option<AckReservation>,
    ) -> Result<Admission> {
        let _guard = self.admission_gate.lock();
        self.check_deferred_epoch(epoch)?;
        let result = match command {
            Command::Publish(command) => self.publish_locked(command.clone()),
            Command::Subscribe(command) => self.subscribe_locked(command.clone()),
            Command::Unsubscribe(command) => self.unsubscribe_locked(command.clone()),
            Command::Acknowledge(_) | Command::AcknowledgeWithOptions { .. } => {
                let reservation = ack.as_ref().expect("deferred ACK owns authority");
                if !reservation.is_current() {
                    return Err(protocol_option_error("acknowledgement token is stale"));
                }
                let admission = self.enqueue_ack_locked(reservation.ack())?;
                ack.take().unwrap().commit();
                Ok(admission)
            }
            _ => Err(protocol_option_error(
                "command does not support deferred admission",
            )),
        };
        result.map_err(|error| self.contextualize(error))
    }

    // All callers hold admission_gate through native admission and completion registration.
    fn publish_locked(&self, command: PublishCommand) -> Result<Admission> {
        self.require_mqtt_admission()?;
        self.admission(self.backend.try_publish(command)?)
    }

    fn subscribe_locked(&self, command: SubscribeCommand) -> Result<Admission> {
        self.require_mqtt_admission()?;
        if command.filters.is_empty() {
            return Err(protocol_option_error(
                "subscribe requires at least one filter",
            ));
        }
        self.admission(self.backend.try_subscribe(command)?)
    }

    fn unsubscribe_locked(&self, command: UnsubscribeCommand) -> Result<Admission> {
        self.require_mqtt_admission()?;
        if command.filters.is_empty() {
            return Err(protocol_option_error(
                "unsubscribe requires at least one filter",
            ));
        }
        self.admission(self.backend.try_unsubscribe(command)?)
    }

    fn enqueue_ack_locked(&self, ack: &PreparedAck) -> Result<Admission> {
        let key = ack.key();
        let admission = self.acknowledgements.track(key)?;
        if let Err(error) = self.backend.try_manual_ack(ack) {
            self.acknowledgements
                .rollback_tracking(key, admission.operation_id);
            return Err(error);
        }
        Ok(admission)
    }

    fn check_deferred_epoch(&self, epoch: u64) -> Result<()> {
        self.require_mqtt_admission()?;
        if self.admission_epoch.load(Ordering::Acquire) != epoch {
            return Err(
                protocol_option_error("session recovery invalidated pending admission")
                    .with_recovery_failure(crate::RecoveryFailure::InProgress),
            );
        }
        Ok(())
    }

    pub(crate) fn set_pending_limits(&mut self, limits: crate::PendingAdmissionLimits) {
        self.pending.set_limits(limits);
    }

    pub(crate) fn client_logging(&self) -> &crate::logging::ClientLogging {
        self.logging
            .get_or_init(crate::logging::ClientLogging::default)
    }

    pub(crate) fn publish_native_diagnostics(&self, value: crate::NativeDiagnosticsSnapshot) {
        let mut next = Arc::new(value);
        let mut cache = self
            .diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::get_mut(&mut next)
            .expect("unpublished capture is uniquely owned")
            .generation = cache
            .as_ref()
            .map_or(1, |previous| previous.generation.saturating_add(1));
        let previous = cache.replace(next);
        drop(cache);
        drop(previous);
    }

    pub(crate) fn cached_native_diagnostics(
        &self,
    ) -> Option<Arc<crate::NativeDiagnosticsSnapshot>> {
        self.diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn terminate_diagnostics(&self) {
        self.diagnostics_terminated.store(true, Ordering::Release);
    }

    pub(crate) fn set_configuration(
        &self,
        control: Arc<crate::configuration_update::ConfigurationControl>,
    ) {
        *self
            .configuration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(control);
    }

    pub(crate) fn configuration_commit_guard(&self) -> Result<AdmissionGuard<'_>> {
        let guard = self.admission_gate.lock();
        self.require_running()?;
        Ok(guard)
    }

    pub(crate) fn new(
        backend: (
            BackendClient,
            Arc<rumqttc_core::session_recovery::SessionRecoveryGate>,
        ),
        acknowledgements: Arc<AcknowledgementCoordinator>,
        connection: ConnectionHandle,
        operations: OperationRegistry,
        shutdown: Arc<ShutdownCoordinator>,
        panic_tx: Sender<()>,
        reconnect: Arc<crate::reconnect::Controller>,
    ) -> Arc<Self> {
        let (backend, recovery) = backend;
        let protocol = match backend {
            BackendClient::V4(_) => ProtocolVersion::V4,
            BackendClient::V5(_) => ProtocolVersion::V5,
        };
        Arc::new(Self {
            #[cfg(feature = "readiness")]
            event_readiness: crate::readiness::Source::new(crate::readiness::SourceKind::Events),
            logging: std::sync::OnceLock::new(),
            logging_identity: AtomicU64::new(0),
            diagnostics: Mutex::new(None),
            diagnostics_terminated: AtomicBool::new(false),
            reconnect,
            error_context: Mutex::new(crate::ErrorContext {
                protocol: Some(protocol),
                phase: Some(crate::ConnectionPhase::Attempt),
                ..Default::default()
            }),
            configuration: Mutex::new(None),
            backend,
            recovery,
            recovery_operation: Mutex::new(None),
            handle_count: AtomicUsize::new(1),
            admission_gate: AdmissionGate::default(),
            pending: crate::pending_admission::Registry::new(),
            admission_epoch: AtomicU64::new(0),
            acknowledgements,
            connection,
            operations,
            shutdown,
            panic_tx,
            session_expiry_zero: std::sync::atomic::AtomicBool::new(true),
            reauthentication_enabled: std::sync::atomic::AtomicBool::new(false),
            reauthentication_pending: Arc::new(AtomicBool::new(false)),
        })
    }

    fn retain_handle(&self) {
        self.handle_count.fetch_add(1, Ordering::Relaxed);
    }

    fn release_handle(&self) -> bool {
        self.handle_count.fetch_sub(1, Ordering::AcqRel) == 1
    }

    pub(crate) fn immediate_shutdown_requested(&self) -> bool {
        self.shutdown.immediate_requested()
    }

    pub(crate) fn set_protocol_admission_state(
        &self,
        session_expiry_zero: bool,
        reauthentication_enabled: bool,
    ) {
        let _admission_guard = self.admission_gate.lock();
        self.session_expiry_zero
            .store(session_expiry_zero, Ordering::Release);
        self.reauthentication_enabled
            .store(reauthentication_enabled, Ordering::Release);
    }

    fn validate_disconnect(&self, payload: &crate::DisconnectProtocolOptions) -> Result<()> {
        self.shutdown.check_payload(payload)?;
        if let crate::DisconnectProtocolOptions::V5(properties) = payload
            && self.session_expiry_zero.load(Ordering::Acquire)
            && properties
                .session_expiry_interval
                .is_some_and(|expiry| expiry > 0)
        {
            return Err(protocol_option_error(
                "DISCONNECT cannot increase a zero CONNECT session expiry",
            ));
        }
        Ok(())
    }

    pub(crate) fn timeout_graceful_shutdown(&self, error: Error) -> bool {
        self.shutdown.timeout_graceful(error)
    }

    pub(crate) fn has_ordered(&self) -> bool {
        cfg!(feature = "ordered-shutdown") && self.shutdown.has_ordered()
    }
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) fn ordered_result(&self) -> Option<Result<crate::Completion>> {
        self.shutdown.ordered_result()
    }
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn observe_ordered(&self) {
        self.shutdown.observe_ordered().await;
    }
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn wait_ordered_abort(&self) {
        self.shutdown.wait_ordered_abort().await;
    }
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) async fn wait_ordered_deadline(&self) {
        self.shutdown.wait_ordered_deadline().await;
    }
    pub(crate) fn ordered_diagnostics(&self, snapshot: &mut crate::DiagnosticsSnapshot) {
        self.shutdown.ordered_diagnostics(snapshot);
        snapshot.reconnect = Some(Box::new(self.reconnect.snapshot()));
    }

    pub(crate) async fn wait_graceful_timeout(&self) {
        self.shutdown.wait_graceful_timeout().await;
    }

    pub(crate) async fn wait_retry_shutdown(&self) {
        self.shutdown.wait_retry_shutdown().await;
    }

    pub(crate) fn notify_progress(&self) {
        self.shutdown.notify_progress();
    }

    pub(crate) fn begin_connection(
        &self,
        protocol: ProtocolVersion,
        session_present: bool,
        maximum_packet_size: Option<u32>,
        discard_pending_acknowledgements: impl FnOnce(),
    ) -> bool {
        let _admission_guard = self.admission_gate.lock();
        if self.recovering() && self.require_running().is_err() {
            return false;
        }
        discard_pending_acknowledgements();
        {
            let mut context = self
                .error_context
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            context.phase = Some(crate::ConnectionPhase::Established);
            context.generation = Some(context.generation.unwrap_or(0).saturating_add(1));
        }
        self.acknowledgements.begin_connection(maximum_packet_size);
        self.connection.connected(ConnectionResult {
            protocol,
            session_present,
        });
        let operation = self.recovery_operation.lock().unwrap().take();
        if let Some(operation) = operation {
            self.recovery.complete();
            self.operations
                .complete(operation, Ok(crate::Completion::SessionRecovered));
        }
        self.shutdown.notify_progress();
        true
    }

    pub(crate) fn terminate_connection_observation(&self, error: Error) {
        self.connection.terminate(error);
    }

    pub(crate) const fn backend(&self) -> &BackendClient {
        &self.backend
    }

    pub(crate) fn prepare_ack(&self, ack: PreparedAck) -> Option<AckToken> {
        let _admission_guard = self.admission_gate.lock();
        self.acknowledgements.insert(ack)
    }

    pub(crate) fn complete_v4_puback(&self, packet_id: u16) {
        self.acknowledgements.complete(AckKey::V4PubAck(packet_id));
    }

    pub(crate) fn complete_v4_pubrec(&self, packet_id: u16) {
        self.acknowledgements.complete(AckKey::V4PubRec(packet_id));
    }

    pub(crate) fn complete_v5_puback(&self, packet_id: u16) {
        self.acknowledgements.complete(AckKey::V5PubAck(packet_id));
    }

    pub(crate) fn complete_v5_pubrec(&self, packet_id: u16) {
        self.acknowledgements.complete(AckKey::V5PubRec(packet_id));
    }

    pub(crate) fn invalidate_connection(&self, error: &Error) {
        self.error_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .phase = Some(crate::ConnectionPhase::Attempt);
        let _admission_guard = self.admission_gate.lock();
        self.acknowledgements.invalidate(error);
    }

    pub(crate) fn fail_acknowledgements(&self, error: &Error) {
        self.acknowledgements.invalidate(error);
    }

    pub(crate) fn fail_all_operations(&self, error: &Error) {
        self.operations.fail_all(error);
    }

    pub(crate) fn poll_error_action(&self) -> PollErrorAction {
        let _admission_guard = self.admission_gate.lock();
        let action = self.shutdown.poll_error_action();
        // Recovery shutdown may interrupt an idle reconnect successfully, but an
        // actual poll failure must reach graceful/ordered shutdown reconciliation.
        // Immediate shutdown retains its explicit cancellation semantics.
        if action == PollErrorAction::Reconnect
            && self.recovering()
            && self.require_running().is_err()
        {
            PollErrorAction::Fail
        } else {
            action
        }
    }

    pub(crate) fn retry_reply_allowed(&self) -> bool {
        self.shutdown.retry_reply_allowed(|| self.recovering())
    }

    // One transaction with shutdown, recovery and host commands. No caller can
    // pause between the readiness check and the debit for starting a cycle.
    pub(crate) fn reconnect_step(&self) -> Result<RetryStep> {
        let _guard = self.admission_gate.lock();
        // The retry wait may already have consumed the immediate-close signal.
        // Starting recovery now could leave a checkpoint clear without a wakeup.
        if self.immediate_shutdown_requested() {
            return Ok(RetryStep::Close);
        }
        if self.recovery_phase_locked() == Some(crate::RecoveryPhase::Quiescing) {
            return Ok(RetryStep::Recovery);
        }
        let phase = self.reconnect.phase();
        // Buffered AUTH/redirect events belong to a cycle already in progress.
        if phase == ReconnectPhase::Attempting {
            return Ok(RetryStep::Poll);
        }
        if self.recovering() && self.require_running().is_err() {
            return Ok(RetryStep::Close);
        }
        match self
            .shutdown
            .reconnect_action(phase == ReconnectPhase::Initial)
        {
            PollErrorAction::CompleteImmediateClose => return Ok(RetryStep::Close),
            PollErrorAction::Fail => {
                return Err(self.reconnect.snapshot().last_failure.unwrap_or_else(|| {
                    Error::new(
                        ErrorKind::Shutdown,
                        "client closed before connection establishment",
                    )
                }));
            }
            PollErrorAction::Reconnect => {}
        }
        // Native deadline/checkpoint cleanup precedes exhaustion and pause.
        #[cfg(feature = "ordered-shutdown")]
        if self.shutdown.ordered_cleanup_required() {
            return Ok(RetryStep::Cleanup);
        }
        self.reconnect.start()
    }

    pub(crate) fn should_drain_admitted_work(&self) -> bool {
        let _admission_guard = self.admission_gate.lock();
        self.shutdown.should_drain_admitted_work()
    }

    pub(crate) fn reconcile_closed(&self) -> ClosedOutcome {
        let _admission_guard = self.admission_gate.lock();
        self.shutdown.reconcile_closed()
    }

    pub(crate) fn reconcile_failed(&self, error: Error) {
        let _admission_guard = self.admission_gate.lock();
        self.shutdown.reconcile_failed(error);
    }

    pub(crate) fn finalize_terminal_failure(&self, error: Error) {
        self.reconcile_failed(error.clone());
        if self.has_ordered() {
            // Panic containment drops the observer alongside execution. Prefer the native
            // receiver's now-ready result before failing the remaining wrapper operations.
            self.shutdown.finish_ordered(Err(error));
        }
    }

    pub(crate) fn recovery_shutdown_committed(&self) -> bool {
        matches!(
            self.state(),
            LifecycleState::Closing | LifecycleState::Closed
        )
    }
    pub(crate) fn recovering(&self) -> bool {
        self.recovery_operation.lock().unwrap().is_some()
    }
    pub(crate) fn recovery_phase(&self) -> Option<crate::RecoveryPhase> {
        // Admission publishes the native latch, observer and operation ID as one transaction.
        // The driver must not interpret the latch until that publication finishes.
        let _guard = self.admission_gate.lock();
        self.recovery_phase_locked()
    }
    fn recovery_phase_locked(&self) -> Option<crate::RecoveryPhase> {
        self.recovery
            .observation()
            .map(|observation| observation.snapshot().phase)
    }
    pub(crate) fn recovery_cleanup_pending(&self) -> bool {
        self.recovery_phase() == Some(crate::RecoveryPhase::Quiescing)
    }
    pub(crate) fn recovery_running(&self) -> bool {
        // Ignore tentative Closing while shutdown admission can still roll back.
        let _guard = self.admission_gate.lock();
        self.require_running().is_ok()
    }
    pub(crate) fn recovery_shutdown_options(&self) -> Option<crate::DisconnectProtocolOptions> {
        // Observe lifecycle and its payload together after tentative admission has
        // either committed or rolled back.
        let _guard = self.admission_gate.lock();
        if self.require_running().is_ok() {
            None
        } else {
            Some(self.shutdown.payload())
        }
    }
    pub(crate) fn shutdown_progress(&self) -> tokio::sync::futures::Notified<'_> {
        self.shutdown.notified()
    }
    pub(crate) async fn recovery_changed(&self) {
        self.recovery.changed().await;
    }
    pub(crate) fn fail_recovery(&self, error: &Error, interrupted: bool) {
        let _guard = self.admission_gate.lock();
        let operation = self.recovery_operation.lock().unwrap().take();
        if let Some(operation) = operation {
            let observation = self
                .recovery
                .observation()
                .expect("admitted recovery owns observation");
            let failure = if interrupted {
                crate::RecoveryFailure::Interrupted
            } else if error.kind() == ErrorKind::Persistence {
                crate::RecoveryFailure::Persistence
            } else if observation.snapshot().abandonment_committed {
                crate::RecoveryFailure::Establishment
            } else {
                crate::RecoveryFailure::Transition
            };
            observation.fail(interrupted);
            self.operations
                .complete(operation, Err(error.clone().with_recovery_failure(failure)));
        }
    }
    fn require_mqtt_admission(&self) -> Result<()> {
        self.require_running()?;
        if self.recovering() {
            return Err(Error::new(
                ErrorKind::Backpressure,
                "session recovery has closed MQTT admission",
            )
            .with_delivery(DeliveryStatus::NotAdmitted)
            .with_retryable(true)
            .with_recovery_failure(crate::RecoveryFailure::InProgress));
        }
        Ok(())
    }

    fn state(&self) -> LifecycleState {
        self.shutdown.state()
    }

    fn require_running(&self) -> Result<()> {
        self.shutdown.require_running()
    }

    pub(crate) fn connection_generation(&self) -> Option<u64> {
        self.error_context().generation
    }

    fn error_context(&self) -> crate::ErrorContext {
        *self
            .error_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn admission(&self, future: crate::operations::CompletionFuture) -> Result<Admission> {
        let context = self.error_context();
        self.operations.register(Box::pin(async move {
            future.await.map_error(|error| error.with_context(context))
        }))
    }

    pub(crate) fn contextualize(&self, error: Error) -> Error {
        error.with_context(self.error_context()).capture_origin()
    }

    fn shutdown_admission(&self) -> Result<Admission> {
        self.operations.allocate()
    }

    fn transition_to_closing(&self) -> Result<()> {
        self.shutdown.transition_to_closing()
    }

    fn restore_running(&self) {
        self.shutdown.restore_running();
    }

    fn best_effort_immediate_close(&self) {
        let _shutdown_guard = self.admission_gate.lock();
        let Some(admission) = self.shutdown.immediate_admission() else {
            return;
        };
        if admission == ImmediateAdmission::StartClosing
            && self.shutdown.transition_to_closing().is_err()
        {
            return;
        }
        self.backend
            .best_effort_disconnect_now(&self.shutdown.payload());
        self.shutdown.commit_immediate(None);
    }
}

/// Cloneable command handle containing only thread-safe client/control senders and shared status.
pub struct ClientHandle {
    shared: Arc<Shared>,
}

impl Clone for ClientHandle {
    fn clone(&self) -> Self {
        self.shared.retain_handle();
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl std::fmt::Debug for ClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHandle")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        if self.shared.release_handle() {
            let logging = self.shared.client_logging().clone();
            logging.enter(|| {
                #[cfg(feature = "tracing")]
                rumqttc_core::scoped_event!(
                    name: "mqtt.wrapper.shutdown_requested",
                    target: "rumqttc::wrapper",
                    tracing::Level::INFO,
                    mode = "immediate",
                );
                self.shared.best_effort_immediate_close();
            });
        }
    }
}

impl ClientHandle {
    /// Reserves shared pending capacity before a foreign caller copies its command.
    /// # Errors
    /// Rejects overload, oversize, shutdown and explicit recovery.
    pub fn reserve_pending_admission(
        &self,
        bytes: usize,
    ) -> Result<crate::PendingAdmissionReservation> {
        let _guard = self.shared.admission_gate.lock();
        self.shared.require_mqtt_admission()?;
        self.shared
            .pending
            .reserve(bytes, self.shared.admission_epoch.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn pending_admission_snapshot(&self) -> crate::PendingAdmissionSnapshot {
        self.shared.pending.snapshot()
    }

    /// Registers an owned attempt using capacity reserved before input construction.
    /// # Errors
    /// Rejects invalid commands, mismatched reservations, shutdown and recovery races.
    pub fn defer_admission(
        &self,
        reservation: crate::PendingAdmissionReservation,
        command: Command,
    ) -> Result<crate::PendingAdmissionHandle> {
        self.shared
            .pending
            .validate_reservation(&reservation, &command)?;
        crate::pending_admission::validate_command(&command, &self.shared.backend)?;
        let _guard = self.shared.admission_gate.lock();
        self.shared.check_deferred_epoch(reservation.epoch)?;
        let ack = match &command {
            Command::Acknowledge(token) => Some(
                self.shared
                    .acknowledgements
                    .reserve(*token, &crate::AcknowledgementProtocolOptions::default())?,
            ),
            Command::AcknowledgeWithOptions { token, protocol } => {
                Some(self.shared.acknowledgements.reserve(*token, protocol)?)
            }
            _ => None,
        };
        self.shared
            .pending
            .register(crate::pending_admission::Job::new(
                command,
                ack,
                reservation,
            ))
    }

    /// Replace logging placement; MQTT state and active logging scopes are unchanged.
    /// # Errors
    /// Returns invalid-state errors for failed registrations or closing logging contexts.
    pub fn set_logging(&self, registration: Option<crate::LoggingRegistration>) -> Result<()> {
        let logging = self.shared.client_logging().clone();
        logging.set(
            registration,
            self.shared.logging_identity.load(Ordering::Relaxed),
        )
    }

    /// Captures independent wrapper observations and shares the last native sample.
    /// This never queues driver work or waits for MQTT/event delivery. Values remain
    /// readable after termination; native data may be indefinitely stale.
    #[must_use]
    pub fn diagnostics_snapshot(&self) -> crate::ClientDiagnosticsSnapshot {
        let native = self.shared.cached_native_diagnostics();
        let configuration_control = self
            .shared
            .configuration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let configuration = configuration_control.map(|control| control.snapshot());
        let mut ordered = crate::DiagnosticsSnapshot::default();
        self.shared.shutdown.ordered_diagnostics(&mut ordered);
        let reconnect = self.shared.reconnect.diagnostic_snapshot();
        let terminated = self.shared.diagnostics_terminated.load(Ordering::Acquire);
        let lifecycle = self.shared.state();
        crate::ClientDiagnosticsSnapshot {
            protocol: match self.shared.backend {
                BackendClient::V4(_) => ProtocolVersion::V4,
                BackendClient::V5(_) => ProtocolVersion::V5,
            },
            lifecycle,
            terminated,
            native,
            reconnect,
            configuration,
            ordered_wrapper: ordered.ordered_shutdown,
            captured_at: std::time::Instant::now(),
        }
    }
    /// Owned retry observation, available after driver termination.
    #[must_use]
    pub fn reconnect_diagnostics(&self) -> crate::ReconnectDiagnostics {
        self.shared.reconnect.snapshot()
    }

    fn schedule_reconnect(&self, command: ScheduleCommand) -> Result<()> {
        let shared = &self.shared;
        let wake = {
            let _guard = shared.admission_gate.lock();
            shared
                .require_running()
                .and_then(|()| shared.reconnect.schedule(command))
                .map_err(|error| shared.contextualize(error))?
        };
        if wake {
            shared.notify_progress();
        }
        Ok(())
    }

    /// Hold all future retries, clearing any unconsumed one-shot request.
    /// The initial cycle, active attempts and established connections continue.
    ///
    /// # Errors
    /// Returns an error if shutdown has started or the policy has stopped or exhausted its budget.
    pub fn pause_reconnect(&self) -> Result<()> {
        self.schedule_reconnect(ScheduleCommand::Pause)
    }

    /// Restore automatic retries at the original deadline, clearing any pending request.
    ///
    /// # Errors
    /// Returns an error if shutdown has started or the policy has stopped or exhausted its budget.
    pub fn resume_reconnect(&self) -> Result<()> {
        self.schedule_reconnect(ScheduleCommand::Resume)
    }

    /// Advance one waiting retry past pause and backoff, preserving the pause setting.
    /// A pending retry decision or a host minimum delay still applies.
    /// Acceptance does not guarantee a connection. Shutdown and retry limits still apply.
    ///
    /// # Errors
    /// Requires a running client with an eligible waiting retry and no pending request.
    pub fn request_reconnect_attempt(&self) -> Result<()> {
        self.schedule_reconnect(ScheduleCommand::RequestAttempt)
    }

    /// Whether automatic retries are paused, including during a one-shot attempt.
    #[must_use]
    pub fn reconnect_paused(&self) -> bool {
        self.shared.reconnect.paused()
    }

    pub(crate) fn has_ordered_close(&self) -> bool {
        self.shared.has_ordered()
    }

    pub(crate) fn check_disconnect_payload(
        &self,
        payload: &crate::DisconnectProtocolOptions,
    ) -> Result<()> {
        self.shared.validate_disconnect(payload)
    }
    pub(crate) const fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    #[must_use]
    pub fn state(&self) -> LifecycleState {
        self.shared.state()
    }

    #[must_use]
    pub fn connection(&self) -> ConnectionHandle {
        self.shared.connection.clone()
    }

    /// Idempotently requests immediate shutdown, including escalation from an
    /// in-progress graceful shutdown.
    ///
    /// This control path is intended for native-wrapper cleanup and finalizers.
    /// It makes no delivery claim for unfinished work and does not wait for the
    /// driver thread to terminate; the owning [`crate::NativeClient`] can subsequently
    /// use [`crate::NativeClient::join`] for bounded cleanup.
    pub fn close_now_idempotent(&self) {
        let logging = self.shared.client_logging().clone();
        logging.enter(|| {
            #[cfg(feature = "tracing")]
            rumqttc_core::scoped_event!(name: "mqtt.wrapper.shutdown_requested", target: "rumqttc::wrapper", tracing::Level::INFO, mode = "immediate");
            self.shared.best_effort_immediate_close();
        });
    }

    /// Terminates the driver through its panic-containment boundary after a host-boundary panic.
    pub fn terminate_for_internal_panic(&self) {
        _ = self.shared.panic_tx.send(());
    }

    /// Nonblocking admission, scoped to the client's current logging registration.
    /// # Errors
    /// Returns an admission error when the command is invalid, the client is closing, or capacity is exhausted.
    pub fn try_admit(&self, command: Command) -> Result<Admission> {
        let logging = self.shared.client_logging().clone();
        logging.enter(|| self.try_admit_logged(command))
    }

    /// Nonblocking admission into the underlying bounded MQTT request channel.
    ///
    /// # Errors
    ///
    /// Returns an error when the command is invalid, the request channel is full or closed, or the
    /// client is shutting down.
    fn try_admit_logged(&self, command: Command) -> Result<Admission> {
        #[cfg(feature = "tracing")]
        let _span = rumqttc_core::scoped_info_span!(name: "mqtt.wrapper.try_admit", target: "rumqttc_wrapper_core::handle", ).entered();
        match command {
            Command::Publish(command) => self.try_publish(command),
            Command::Subscribe(command) => self.try_subscribe(command),
            Command::Unsubscribe(filters) => self.try_unsubscribe(filters),
            Command::Acknowledge(token) => {
                self.try_acknowledge(token, &crate::AcknowledgementProtocolOptions::default())
            }
            Command::AcknowledgeWithOptions { token, protocol } => {
                self.try_acknowledge(token, &protocol)
            }
            Command::Reauthenticate(properties) => self.try_reauthenticate(properties.as_ref()),
            Command::GracefulDisconnect { timeout } => {
                self.try_close(timeout, crate::DisconnectProtocolOptions::VersionNeutral)
            }
            Command::OrderedDisconnect { timeout } => {
                self.try_ordered_close(timeout, crate::DisconnectProtocolOptions::VersionNeutral)
            }
            Command::OrderedDisconnectWithOptions { timeout, protocol } => {
                self.try_ordered_close(timeout, protocol)
            }
            Command::ImmediateDisconnect => {
                self.try_close_now(crate::DisconnectProtocolOptions::VersionNeutral)
            }
            Command::GracefulDisconnectWithOptions { timeout, protocol } => {
                self.try_close(timeout, protocol)
            }
            Command::ImmediateDisconnectWithOptions { protocol } => self.try_close_now(protocol),
            Command::RecoverSession => self.try_recover_session(),
            Command::Diagnostics => self.try_diagnostics(),
            Command::UpdateConfiguration(update) => self.try_configuration_update(*update),
        }
        .map_err(|error| self.shared.contextualize(error))
    }

    /// Atomically admits an owned partial update. Completion means staging, not activation.
    /// # Errors
    /// Returns an error for invalid inputs, full update capacity, or a closing client.
    pub fn try_configuration_update(
        &self,
        update: crate::RuntimeConfigUpdate,
    ) -> Result<Admission> {
        let guard = self.shared.admission_gate.lock();
        self.shared.require_running()?;
        let control = self
            .shared
            .configuration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                Error::new(ErrorKind::Internal, "configuration control is unavailable")
            })?;
        // Keep the caller's owners alive while a rejected copied proposal drops.
        // Final host-owner destruction may reenter client admission.
        let result = control.admit(&update, &self.shared.operations);
        drop(guard);
        drop(update);
        result.map_err(|error| self.shared.contextualize(error))
    }

    /// Returns owned redacted values; effective tuning is cached at a native poll boundary.
    /// # Errors
    /// Returns an internal error if configuration control was not installed.
    pub fn configuration_snapshot(&self) -> Result<crate::ConfigurationSnapshot> {
        self.shared
            .configuration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|control| control.snapshot())
            .ok_or_else(|| Error::new(ErrorKind::Internal, "configuration control is unavailable"))
    }

    /// Waits asynchronously for request-channel capacity and, for MQTT 5, negotiated
    /// capabilities, checkpoint recovery and retained publish capacity.
    ///
    /// # Errors
    ///
    /// Returns an error when the command is invalid, the request channel closes, or the client is
    /// shutting down. A publish exceeding its individual byte limit fails without waiting.
    pub async fn admit_async(&self, command: Command) -> Result<Admission> {
        let logging = self.shared.client_logging().clone();
        logging.future(self.admit_async_logged(command)).await
    }

    async fn admit_async_logged(&self, command: Command) -> Result<Admission> {
        #[cfg(feature = "tracing")]
        let span = rumqttc_core::scoped_info_span!(name: "mqtt.wrapper.admit", target: "rumqttc_wrapper_core::handle", );
        let work = async move {
            match command {
                Command::Publish(command) => self.publish(command).await,
                Command::Subscribe(command) => self.subscribe(command).await,
                Command::Unsubscribe(filters) => self.unsubscribe(filters).await,
                Command::Acknowledge(token) => {
                    self.acknowledge(token, &crate::AcknowledgementProtocolOptions::default())
                        .await
                }
                Command::AcknowledgeWithOptions { token, protocol } => {
                    self.acknowledge(token, &protocol).await
                }
                Command::Reauthenticate(properties) => {
                    self.retry_on_backpressure(|| self.try_reauthenticate(properties.as_ref()))
                        .await
                }
                Command::OrderedDisconnect { timeout } => {
                    self.retry_on_backpressure(|| {
                        self.try_ordered_close(
                            timeout,
                            crate::DisconnectProtocolOptions::VersionNeutral,
                        )
                    })
                    .await
                }
                Command::OrderedDisconnectWithOptions { timeout, protocol } => {
                    self.retry_on_backpressure(|| self.try_ordered_close(timeout, protocol.clone()))
                        .await
                }
                // Ordinary shutdown and diagnostics use priority/control paths and never wait for the publish queue.
                other => self.try_admit(other),
            }
            .map_err(|error| self.shared.contextualize(error))
        };
        #[cfg(feature = "tracing")]
        {
            use tracing::Instrument as _;
            work.instrument(span).await
        }
        #[cfg(not(feature = "tracing"))]
        work.await
    }

    /// Blocking counterpart to [`Self::admit_async`].
    ///
    /// # Blocking
    ///
    /// This function blocks the calling thread while it waits for request-channel capacity. Do
    /// not call it from a JavaScript event-loop thread, a Python async-executor thread, or another
    /// latency-sensitive async thread. Native wrappers should expose it only through an explicitly
    /// blocking API or invoke it on a wrapper-owned worker thread. Async wrappers should normally
    /// use [`Self::admit_async`], while callers that cannot wait should use [`Self::try_admit`].
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::admit_async`].
    pub fn admit(&self, command: Command) -> Result<Admission> {
        futures_executor::block_on(self.admit_async(command))
    }

    async fn retry_on_backpressure(
        &self,
        mut attempt: impl FnMut() -> Result<Admission>,
    ) -> Result<Admission> {
        loop {
            let progress = self.shared.shutdown.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            match attempt() {
                Err(error) if error.kind() == ErrorKind::Backpressure => progress.await,
                result => return result,
            }
        }
    }

    fn try_publish(&self, command: PublishCommand) -> Result<Admission> {
        let _admission_guard = self.shared.admission_gate.lock();
        self.shared.publish_locked(command)
    }

    fn try_reauthenticate(&self, properties: Option<&crate::AuthProperties>) -> Result<Admission> {
        let _guard = self.shared.admission_gate.lock();
        self.shared.require_mqtt_admission()?;
        if matches!(self.shared.backend, BackendClient::V4(_)) {
            return Err(protocol_option_error("reauthentication requires MQTT 5"));
        }
        if !self.shared.reauthentication_enabled.load(Ordering::Acquire) {
            return Err(
                Error::auth(crate::AuthFailure::Method).with_delivery(DeliveryStatus::NotAdmitted)
            );
        }
        if properties.is_some() {
            return Err(protocol_option_error(
                "reauthentication properties must come from the configured authenticator",
            ));
        }
        if self
            .shared
            .reauthentication_pending
            .swap(true, Ordering::AcqRel)
        {
            return self.shared.admission(Box::pin(async {
                Err(Error::auth(crate::AuthFailure::Overlapping)
                    .with_delivery(DeliveryStatus::NotAdmitted))
                .into()
            }));
        }
        let guard = ReauthenticationAdmission(Arc::clone(&self.shared.reauthentication_pending));
        let completion = self.shared.backend.try_reauthenticate(None)?;
        self.shared.admission(Box::pin(async move {
            let _guard = guard;
            completion.await
        }))
    }

    async fn publish(&self, command: PublishCommand) -> Result<Admission> {
        loop {
            let native = self.shared.backend.publish_waiter();
            let progress = self.shared.shutdown.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            match self.try_publish(command.clone()) {
                Err(error) if error.kind() == ErrorKind::Backpressure => {
                    if let Some(native) = native {
                        tokio::select! { () = native.wait_async() => {}, () = &mut progress => {} }
                    } else {
                        progress.await;
                    }
                }
                result => return result,
            }
        }
    }

    /// Coherent live publish accounting. Available only on MQTT 5 clients.
    ///
    /// # Errors
    /// Returns an admission error for MQTT 3.1.1 clients.
    pub fn publish_budget_snapshot(&self) -> Result<crate::PublishBudgetSnapshot> {
        self.shared
            .backend
            .publish_budget_snapshot()
            .map_err(|error| self.shared.contextualize(error))
    }

    fn try_subscribe(&self, command: SubscribeCommand) -> Result<Admission> {
        let _admission_guard = self.shared.admission_gate.lock();
        self.shared.subscribe_locked(command)
    }

    async fn subscribe(&self, command: SubscribeCommand) -> Result<Admission> {
        self.retry_on_backpressure(|| self.try_subscribe(command.clone()))
            .await
    }

    fn try_unsubscribe(&self, command: UnsubscribeCommand) -> Result<Admission> {
        let _admission_guard = self.shared.admission_gate.lock();
        self.shared.unsubscribe_locked(command)
    }

    async fn unsubscribe(&self, command: UnsubscribeCommand) -> Result<Admission> {
        self.retry_on_backpressure(|| self.try_unsubscribe(command.clone()))
            .await
    }

    fn reserve_ack(
        &self,
        token: AckToken,
        options: &crate::AcknowledgementProtocolOptions,
    ) -> Result<AckReservation> {
        self.shared.require_mqtt_admission()?;
        self.shared.acknowledgements.reserve(token, options)
    }

    fn try_enqueue_ack(&self, ack: &PreparedAck) -> Result<Admission> {
        self.shared.enqueue_ack_locked(ack)
    }

    fn try_acknowledge(
        &self,
        token: AckToken,
        options: &crate::AcknowledgementProtocolOptions,
    ) -> Result<Admission> {
        let _admission_guard = self.shared.admission_gate.lock();
        let reservation = self.reserve_ack(token, options)?;
        let admission = self.try_enqueue_ack(reservation.ack())?;
        reservation.commit();
        Ok(admission)
    }

    async fn acknowledge(
        &self,
        token: AckToken,
        options: &crate::AcknowledgementProtocolOptions,
    ) -> Result<Admission> {
        self.retry_on_backpressure(|| self.try_acknowledge(token, options))
            .await
    }

    fn try_ordered_close(
        &self,
        timeout: Option<Duration>,
        protocol: crate::DisconnectProtocolOptions,
    ) -> Result<Admission> {
        let _guard = self.shared.admission_gate.lock();
        self.try_ordered_close_locked(timeout, protocol)
    }

    fn try_ordered_close_locked(
        &self,
        timeout: Option<Duration>,
        protocol: crate::DisconnectProtocolOptions,
    ) -> Result<Admission> {
        if !cfg!(feature = "ordered-shutdown") {
            return Err(Error::configuration("ordered-shutdown feature is disabled")
                .with_delivery(DeliveryStatus::NotAdmitted));
        }
        self.shared.require_running()?;
        self.shared.validate_disconnect(&protocol)?;
        if timeout.is_some_and(|timeout| std::time::Instant::now().checked_add(timeout).is_none()) {
            return Err(protocol_option_error("ordered shutdown duration overflow"));
        }
        let admission = self.shared.shutdown_admission()?;
        let admission_context = self.shared.error_context();
        // The native fence commits first, while this gate excludes all wrapper producers.
        match self
            .shared
            .backend
            .try_ordered_disconnect(timeout, &protocol)
        {
            Ok(native) => {
                self.shared.transition_to_closing()?;
                self.shared.shutdown.commit_payload(protocol);
                self.shared
                    .shutdown
                    .commit_ordered(&admission, native, admission_context);
                Ok(admission)
            }
            Err(error) => {
                self.shared.operations.cancel(admission.operation_id);
                Err(error)
            }
        }
    }

    pub(crate) fn ordered_close_observer(
        &self,
        timeout: Duration,
        protocol: crate::DisconnectProtocolOptions,
    ) -> Result<crate::CompletionHandle> {
        if !cfg!(feature = "ordered-shutdown") {
            return Err(Error::configuration("ordered-shutdown feature is disabled"));
        }
        let started = std::time::Instant::now();
        #[cfg(feature = "ordered-shutdown")]
        let _guard = self
            .shared
            .admission_gate
            .0
            .try_lock_for(timeout)
            .ok_or_else(|| {
                Error::new(ErrorKind::Timeout, "ordered close admission wait timed out")
                    .with_delivery(DeliveryStatus::NotAdmitted)
            })?;
        self.shared.validate_disconnect(&protocol)?;
        if let Some(completion) = self.shared.shutdown.ordered_completion() {
            return Ok(completion);
        }
        self.try_ordered_close_locked(Some(timeout.saturating_sub(started.elapsed())), protocol)
            .map(|admission| admission.completion)
    }

    fn try_close(
        &self,
        timeout: Option<Duration>,
        protocol: crate::DisconnectProtocolOptions,
    ) -> Result<Admission> {
        #[cfg(feature = "tracing")]
        rumqttc_core::scoped_event!(name: "mqtt.wrapper.shutdown_requested", target: "rumqttc::wrapper", tracing::Level::INFO, mode = "graceful");
        let _shutdown_guard = self.shared.admission_gate.lock();
        self.shared.validate_disconnect(&protocol)?;
        if !self.shared.shutdown.graceful_admission_allowed() {
            return Err(
                Error::new(ErrorKind::Shutdown, "client is already closing or closed")
                    .with_delivery(DeliveryStatus::NotAdmitted),
            );
        }
        let admission = self.shared.shutdown_admission()?;
        if let Err(error) = self.shared.transition_to_closing() {
            self.shared.operations.cancel(admission.operation_id);
            return Err(error);
        }
        let result = self.shared.backend.try_disconnect(timeout, &protocol);
        if let Err(error) = result {
            self.shared.restore_running();
            self.shared.operations.cancel(admission.operation_id);
            return Err(error);
        }
        self.shared.shutdown.commit_payload(protocol);
        self.shared.shutdown.commit_graceful(&admission);
        self.shared.shutdown.set_graceful_timeout(timeout);
        Ok(admission)
    }

    fn try_close_now(&self, protocol: crate::DisconnectProtocolOptions) -> Result<Admission> {
        #[cfg(feature = "tracing")]
        rumqttc_core::scoped_event!(name: "mqtt.wrapper.shutdown_requested", target: "rumqttc::wrapper", tracing::Level::INFO, mode = "immediate");
        let _shutdown_guard = self.shared.admission_gate.lock();
        self.shared.validate_disconnect(&protocol)?;
        let Some(immediate_admission) = self.shared.shutdown.immediate_admission() else {
            return Err(
                Error::new(ErrorKind::Shutdown, "client is already closing or closed")
                    .with_delivery(DeliveryStatus::NotAdmitted),
            );
        };
        let newly_closing = immediate_admission == ImmediateAdmission::StartClosing;
        let admission = self.shared.shutdown_admission()?;
        if newly_closing && let Err(error) = self.shared.transition_to_closing() {
            self.shared.operations.cancel(admission.operation_id);
            return Err(error);
        }
        let result = self.shared.backend.try_disconnect_now(&protocol);
        // Expiry closes native admission before retained cleanup ends. Explicit ordered abort
        // still commits wrapper cancellation when another native request is no longer possible.
        if let Err(error) = result
            && !(self.shared.has_ordered() && error.kind() == ErrorKind::Shutdown)
        {
            if newly_closing {
                self.shared.restore_running();
            }
            self.shared.operations.cancel(admission.operation_id);
            return Err(error);
        }
        self.shared.shutdown.commit_payload(protocol);
        self.shared.shutdown.commit_immediate(Some(&admission));
        Ok(admission)
    }

    fn try_recover_session(&self) -> Result<Admission> {
        let _guard = self.shared.admission_gate.lock();
        self.shared
            .require_running()
            .map_err(|error| error.with_recovery_failure(crate::RecoveryFailure::Unavailable))?;
        let rejected = || {
            Error::new(
                ErrorKind::Shutdown,
                "session recovery requires a disconnected client without active recovery",
            )
            .with_code(crate::ErrorCode::InvalidState)
            .with_delivery(DeliveryStatus::NotAdmitted)
            .with_recovery_failure(if self.shared.recovering() {
                crate::RecoveryFailure::InProgress
            } else {
                crate::RecoveryFailure::Unavailable
            })
        };
        // Eligibility must win over registry capacity for overlapping/connected requests.
        // Native establishment can race allocation, so request rechecks atomically below.
        if !self.shared.recovery.can_request() {
            return Err(rejected());
        }
        let admission =
            self.shared.operations.allocate().map_err(|error| {
                error.with_recovery_failure(crate::RecoveryFailure::Unavailable)
            })?;
        let Some(observation) = self.shared.recovery.request() else {
            self.shared.operations.cancel(admission.operation_id);
            return Err(rejected());
        };
        admission.completion.observe_recovery(observation);
        self.shared.admission_epoch.fetch_add(1, Ordering::AcqRel);
        *self.shared.recovery_operation.lock().unwrap() = Some(admission.operation_id);
        self.shared.notify_progress();
        Ok(admission)
    }

    fn try_diagnostics(&self) -> Result<Admission> {
        let _admission_guard = self.shared.admission_gate.lock();
        if !self.shared.has_ordered() {
            self.shared.require_running()?;
        }
        self.shared.operations.register_diagnostics()
    }
}

pub fn duration_to_u16(duration: Duration, name: &str) -> Result<u16> {
    u16::try_from(duration.as_secs())
        .map_err(|_| Error::configuration(format!("{name} exceeds u16 seconds")))
}

#[test]
fn reconnect_rechecks_committed_immediate_close_before_recovery_after_wakeup() {
    for config in [
        crate::ClientConfig::v4("recovery", "localhost", 1883),
        crate::ClientConfig::v5("recovery", "localhost", 1883),
    ] {
        let (client, driver) = crate::backend::build(config).unwrap();
        let (operations, _receivers) = OperationRegistry::new(1);
        let (immediate_tx, immediate_rx) = flume::unbounded();
        let (panic_tx, _panic_rx) = flume::unbounded();
        let shared = Shared::new(
            (client, driver.recovery_gate()),
            AcknowledgementCoordinator::new(1, operations.clone()),
            ConnectionHandle::new(),
            operations.clone(),
            ShutdownCoordinator::new(operations, immediate_tx),
            panic_tx,
            crate::reconnect::Controller::new(crate::ReconnectPolicy::Legacy),
        );
        let handle = ClientHandle::new(shared.clone());
        assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Poll);
        handle.pause_reconnect().unwrap();
        shared
            .reconnect
            .failed(Error::new(ErrorKind::Network, "offline"));
        assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Wait(None));

        handle.try_admit(Command::RecoverSession).unwrap();
        assert!(shared.recovery_cleanup_pending());
        handle.try_admit(Command::ImmediateDisconnect).unwrap();
        // Model wait_reconnect winning the receive before rechecking the gate.
        immediate_rx.try_recv().unwrap();
        assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Close);
        assert_eq!(handle.reconnect_diagnostics().cycles_started, 1);
    }
}

#[test]
fn retry_responses_check_committed_limits_before_the_driver_wakes() {
    use crate::ErrorCode;

    for close in [false, true] {
        let config = crate::ClientConfig::v5("race", "localhost", 1883);
        let (client, driver) = crate::backend::build(config).unwrap();
        let (operations, _receivers) = OperationRegistry::new(1);
        let (immediate_tx, _immediate_rx) = flume::unbounded();
        let (panic_tx, _panic_rx) = flume::unbounded();
        let shared = Shared::new(
            (client, driver.recovery_gate()),
            AcknowledgementCoordinator::new(1, operations.clone()),
            ConnectionHandle::new(),
            operations.clone(),
            ShutdownCoordinator::new(operations, immediate_tx),
            panic_tx,
            crate::reconnect::Controller::new(crate::ReconnectPolicy::Classified(
                crate::ReconnectConfig::default(),
            )),
        );
        shared.reconnect.enable_decisions();
        let handle = ClientHandle::new(shared.clone());
        assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Poll);
        shared
            .reconnect
            .failed(shared.contextualize(Error::new(ErrorKind::Network, "offline")));
        assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Decide);
        let (tx, rx) = flume::bounded(1);
        let callback = crate::RetryDecisionConfig {
            timeout: Duration::from_secs(1),
            decide: Arc::new(move |_, reply| tx.send(reply).unwrap()),
        };
        callback.dispatch(&shared);
        let reply = rx.try_recv().unwrap();
        handle.request_reconnect_attempt().unwrap();
        if close {
            handle.try_admit(Command::ImmediateDisconnect).unwrap();
        } else {
            shared.reconnect.expire_pending_decision();
        }
        assert_eq!(
            reply
                .complete(crate::RetryDecision::Retry)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidState
        );
        if close {
            assert_eq!(shared.reconnect_step().unwrap(), RetryStep::Close);
        } else {
            assert_eq!(
                shared.reconnect_step().unwrap_err().code(),
                ErrorCode::RetryDecisionTimeout
            );
        }
        assert_eq!(handle.reconnect_diagnostics().cycles_started, 1);
    }
}

#[cfg(test)]
mod acknowledgement_tests {
    use super::*;
    use crate::{AcknowledgementProtocolOptions, Completion, V5AcknowledgementOptions};

    fn pending_client() -> (ClientHandle, flume::Receiver<rumqttc_v5::Request>) {
        let (tx, rx) = flume::bounded(1);
        let (operations, _receivers) = OperationRegistry::new(1);
        let acknowledgements = AcknowledgementCoordinator::new(7, operations.clone());
        let (immediate_tx, _) = flume::bounded(1);
        let shutdown = ShutdownCoordinator::new(operations.clone(), immediate_tx);
        let (panic_tx, _) = flume::bounded(1);
        let shared = Shared::new(
            (
                BackendClient::V5(rumqttc_v5::AsyncClient::from_senders(tx)),
                rumqttc_core::session_recovery::SessionRecoveryGate::new(
                    "test".into(),
                    "test".into(),
                ),
            ),
            acknowledgements,
            ConnectionHandle::new(),
            operations,
            shutdown,
            panic_tx,
            crate::reconnect::Controller::new(crate::ReconnectPolicy::Legacy),
        );
        (ClientHandle::new(shared), rx)
    }

    pub(super) fn client() -> (ClientHandle, flume::Receiver<rumqttc_v5::Request>) {
        let (handle, rx) = pending_client();
        handle
            .shared
            .begin_connection(ProtocolVersion::V5, false, Some(100), || {});
        (handle, rx)
    }

    #[test]
    fn observation_generation_tracks_accepted_connections_independently_of_ack_invalidation() {
        let (handle, _rx) = pending_client();
        let shared = &handle.shared;
        assert_eq!(shared.connection_generation(), None);
        let error = Error::new(ErrorKind::Network, "connection lost");
        shared.invalidate_connection(&error);
        assert_eq!(shared.connection_generation(), None);
        shared.begin_connection(ProtocolVersion::V5, false, None, || {});
        assert_eq!(shared.connection_generation(), Some(1));
        shared.invalidate_connection(&error);
        assert_eq!(shared.connection_generation(), Some(1));
        shared.begin_connection(ProtocolVersion::V5, false, None, || {});
        assert_eq!(shared.connection_generation(), Some(2));
    }

    pub(super) fn ack_token(handle: &ClientHandle, id: u16) -> AckToken {
        handle
            .shared
            .prepare_ack(PreparedAck::V5(rumqttc_v5::ManualAck::PubAck(
                rumqttc_v5::PubAck::new(id, None),
            )))
            .unwrap()
    }

    fn custom(token: AckToken, reason_code: u8, text: &str) -> Command {
        Command::AcknowledgeWithOptions {
            token,
            protocol: AcknowledgementProtocolOptions::V5(V5AcknowledgementOptions {
                reason_code,
                reason_string: Some(text.into()),
                user_properties: vec![("k".into(), "v".into())],
            }),
        }
    }

    #[test]
    fn backpressure_restores_original_ack_for_custom_and_default_retries() {
        let (handle, rx) = client();
        handle
            .try_admit(Command::Acknowledge(ack_token(&handle, 1)))
            .unwrap();
        for (id, use_options) in [(2, true), (3, false)] {
            let token = ack_token(&handle, id);
            let error = handle.try_admit(custom(token, 0x99, "failed")).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Backpressure);
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let admission = handle
                .try_admit(if use_options {
                    custom(token, 0x83, "replacement")
                } else {
                    Command::Acknowledge(token)
                })
                .unwrap();
            let rumqttc_v5::Request::PubAck(ack) = rx.recv_timeout(Duration::from_secs(1)).unwrap()
            else {
                panic!()
            };
            if use_options {
                assert_eq!(ack.reason as u8, 0x83);
                assert_eq!(
                    ack.properties.unwrap().reason_string.as_deref(),
                    Some("replacement")
                );
            } else {
                assert_eq!(ack.reason as u8, 0);
                assert!(ack.properties.is_none());
            }
            handle.shared.complete_v5_puback(id);
            assert_eq!(
                admission.completion.wait().unwrap(),
                Completion::Acknowledged
            );
            // Refill the request channel for the next iteration.
            handle
                .try_admit(Command::Acknowledge(ack_token(&handle, id + 10)))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn cancelled_capacity_wait_restores_token_and_options_retry_wakes() {
        let (handle, rx) = client();
        handle
            .try_admit(Command::Acknowledge(ack_token(&handle, 1)))
            .unwrap();
        let token = ack_token(&handle, 2);
        {
            let future = handle.admit_async(custom(token, 0x99, "cancelled"));
            tokio::pin!(future);
            assert!(futures_util::poll!(&mut future).is_pending());
        }
        let future = handle.admit_async(custom(token, 0x83, "replacement"));
        tokio::pin!(future);
        assert!(futures_util::poll!(&mut future).is_pending());
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        handle.shared.notify_progress();
        let admission = future.await.unwrap();
        let rumqttc_v5::Request::PubAck(ack) = rx.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!()
        };
        assert_eq!(ack.reason as u8, 0x83);
        assert_eq!(
            ack.properties.unwrap().reason_string.as_deref(),
            Some("replacement")
        );
        drop(admission.completion);
        handle.shared.complete_v5_puback(2);
        assert!(handle.try_admit(Command::Acknowledge(token)).is_err());
    }
}

#[cfg(test)]
#[path = "backend/diagnostics_tests.rs"]
mod diagnostics_tests;

#[cfg(test)]
#[path = "pending_admission/core_tests.rs"]
mod pending_tests;
