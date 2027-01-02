use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

const HAS_CONFIGURATION_REVISION: u8 = 1;
const ORIGIN_CAPTURED: u8 = 2;
const SOURCE_TRUNCATED: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Configuration,
    Admission,
    Backpressure,
    Network,
    Tls,
    Protocol,
    Authentication,
    Persistence,
    Timeout,
    Shutdown,
    Internal,
}

/// Stable machine-readable classification shared by native host wrappers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidState,
    PublishCapabilitiesPending,
    PublishRecoveryPending,
    PublishBudgetExhausted,
    PublishTooLarge,
    PublishRejected,
    PublishSessionReset,
    PublishAliasReplayUnavailable,
    PublishRestoreBudgetExceeded,

    ConfigurationInvalid,
    ConfigurationUpdateUnsupported,
    ConfigurationUpdateTooLarge,
    CommandInvalid,
    RequestBackpressure,
    Network,
    Tls,
    Protocol,
    Authentication,
    Persistence,
    Timeout,
    Shutdown,
    BrokerRejected,
    EventBufferOverflow,
    InternalPanic,
    ReconnectExhausted,
    WebSocketHandshake,
    Internal,
    RetryStopped,
    RetryDecisionTimeout,
    RetryDecisionAbandoned,
}

impl ErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidState => "INVALID_STATE",
            Self::PublishCapabilitiesPending => "PUBLISH_CAPABILITIES_PENDING",
            Self::PublishRecoveryPending => "PUBLISH_RECOVERY_PENDING",
            Self::PublishBudgetExhausted => "PUBLISH_BUDGET_EXHAUSTED",
            Self::PublishTooLarge => "PUBLISH_TOO_LARGE",
            Self::PublishRejected => "PUBLISH_REJECTED",
            Self::PublishSessionReset => "PUBLISH_SESSION_RESET",
            Self::PublishAliasReplayUnavailable => "PUBLISH_ALIAS_REPLAY_UNAVAILABLE",
            Self::PublishRestoreBudgetExceeded => "PUBLISH_RESTORE_BUDGET_EXCEEDED",
            Self::ConfigurationInvalid => "CONFIGURATION_INVALID",
            Self::ConfigurationUpdateUnsupported => "CONFIGURATION_UPDATE_UNSUPPORTED",
            Self::ConfigurationUpdateTooLarge => "CONFIGURATION_UPDATE_TOO_LARGE",
            Self::CommandInvalid => "COMMAND_INVALID",
            Self::RequestBackpressure => "REQUEST_BACKPRESSURE",
            Self::Network => "NETWORK",
            Self::Tls => "TLS",
            Self::Protocol => "PROTOCOL",
            Self::Authentication => "AUTHENTICATION",
            Self::Persistence => "PERSISTENCE",
            Self::Timeout => "TIMEOUT",
            Self::Shutdown => "SHUTDOWN",
            Self::BrokerRejected => "BROKER_REJECTED",
            Self::EventBufferOverflow => "EVENT_BUFFER_OVERFLOW",
            Self::WebSocketHandshake => "WEBSOCKET_HANDSHAKE",
            Self::InternalPanic => "INTERNAL_PANIC",
            Self::RetryStopped => "RETRY_STOPPED",
            Self::RetryDecisionTimeout => "RETRY_DECISION_TIMEOUT",
            Self::RetryDecisionAbandoned => "RETRY_DECISION_ABANDONED",
            Self::ReconnectExhausted => "RECONNECT_EXHAUSTED",
            Self::Internal => "INTERNAL",
        }
    }
}

const fn defaults(kind: ErrorKind) -> (ErrorCode, bool) {
    match kind {
        ErrorKind::Configuration => (ErrorCode::ConfigurationInvalid, false),
        ErrorKind::Admission => (ErrorCode::CommandInvalid, false),
        ErrorKind::Backpressure => (ErrorCode::RequestBackpressure, true),
        ErrorKind::Network => (ErrorCode::Network, true),
        ErrorKind::Tls => (ErrorCode::Tls, true),
        ErrorKind::Protocol => (ErrorCode::Protocol, false),
        ErrorKind::Authentication => (ErrorCode::Authentication, false),
        ErrorKind::Persistence => (ErrorCode::Persistence, false),
        ErrorKind::Timeout => (ErrorCode::Timeout, true),
        ErrorKind::Shutdown => (ErrorCode::Shutdown, false),
        ErrorKind::Internal => (ErrorCode::Internal, false),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeliveryStatus {
    #[default]
    NotApplicable,
    NotAdmitted,
    Rejected,
    Ambiguous,
}

/// Context independent of formatted diagnostic text. Generation identifies an
/// installed connection; it is absent before the first successful CONNACK.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ErrorContext {
    pub protocol: Option<crate::ProtocolVersion>,
    pub phase: Option<crate::ConnectionPhase>,
    pub generation: Option<u64>,
    pub operation_id: Option<crate::OperationId>,
}

#[derive(Clone, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    kind: ErrorKind,
    code: ErrorCode,
    retryable: bool,
    delivery: DeliveryStatus,
    message: Arc<str>,
    broker_reason: Option<u8>,
    // Keep the presence flag separate so it packs with the other small fields.
    // An inline Option<u64> pushes the combined error over the large-Err threshold.
    configuration_revision: u64,
    flags: u8,
    publish_failure: Option<crate::PublishFailure>,
    store_failure: Option<std::num::NonZeroU8>,
    auth_failure: Option<crate::AuthFailure>,
    redirect_failure: Option<crate::RedirectFailure>,
    transport_failure: Option<crate::TransportFailure>,
    websocket_failure: Option<crate::WebSocketHandshakeFailure>,
    tls_callback_failure: Option<crate::TlsCallbackFailure>,
    ordered_failure: Option<crate::OrderedDisconnectFailure>,
    recovery_failure: Option<crate::RecoveryFailure>,
    details: Option<Arc<ErrorDetails>>,
    context: ErrorContext,
    #[source]
    source: Option<Arc<dyn StdError + Send + Sync>>,
}

// Reuse the former exhaustion pointer so ordinary error/results do not grow.
#[derive(Clone, Default)]
struct ErrorDetails {
    #[cfg(feature = "file-session-store")]
    file: Option<crate::FileStoreError>,
    native: Option<crate::NativeFailureDetails>,
    exhaustion: Option<crate::ReconnectExhaustion>,
}

impl Error {
    #[must_use]
    pub fn native_failure(&self) -> Option<&crate::NativeFailureDetails> {
        self.details.as_ref()?.native.as_ref()
    }

    pub(crate) fn with_native_failure(
        mut self,
        native: Option<crate::NativeFailureDetails>,
    ) -> Self {
        if let Some(native) = native {
            Arc::make_mut(self.details.get_or_insert_with(Default::default)).native = Some(native);
        }
        self
    }

    // A hidden callback failure may prohibit retries even under the legacy policy.
    pub(crate) const fn with_truncated_source(mut self) -> Self {
        self.flags |= SOURCE_TRUNCATED;
        self.retryable = false;
        self
    }

    pub(crate) const fn source_truncated(&self) -> bool {
        self.flags & SOURCE_TRUNCATED != 0
    }

    /// Freeze connection provenance, including intentional absence, at its source.
    pub(crate) const fn capture_origin(mut self) -> Self {
        self.flags |= ORIGIN_CAPTURED;
        self
    }

    const fn origin_captured(&self) -> bool {
        self.flags & ORIGIN_CAPTURED != 0
    }

    /// Diagnostic summaries retain typed context, never opaque source owners or text.
    pub(crate) fn diagnostic_copy(&self) -> Self {
        let mut value = self.clone();
        value.message = Arc::from(self.code.as_str());
        value.source = None;
        if value.reconnect_exhaustion().is_some() {
            let details = ErrorDetails {
                native: self.native_failure().copied(),
                exhaustion: None,
                #[cfg(feature = "file-session-store")]
                file: self.details.as_ref().and_then(|d| d.file),
            };
            let keep = details.native.is_some();
            #[cfg(feature = "file-session-store")]
            let keep = keep || details.file.is_some();
            value.details = keep.then(|| Arc::new(details));
        }
        value
    }
    pub(crate) fn reconnect_exhausted(mut details: crate::ReconnectExhaustion) -> Self {
        details.last_failure = details.last_failure.as_ref().map(Self::diagnostic_copy);
        let context = details
            .last_failure
            .as_ref()
            .map_or_else(ErrorContext::default, Self::context);
        let mut error = Self::new(ErrorKind::Network, "reconnect retry budget exhausted")
            .with_code(ErrorCode::ReconnectExhausted)
            .with_retryable(false)
            .with_context(context);
        error = error.with_configuration_revision(
            details
                .last_failure
                .as_ref()
                .and_then(Self::configuration_revision),
        );
        error.details = Some(Arc::new(ErrorDetails {
            exhaustion: Some(details),
            ..Default::default()
        }));
        error.capture_origin()
    }

    #[must_use]
    pub fn reconnect_exhaustion(&self) -> Option<&crate::ReconnectExhaustion> {
        self.details.as_ref()?.exhaustion.as_ref()
    }

    #[must_use]
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        let (code, retryable) = defaults(kind);
        Self {
            kind,
            code,
            retryable,
            delivery: DeliveryStatus::NotApplicable,
            message: Arc::from(message.into()),
            broker_reason: None,
            configuration_revision: 0,
            flags: 0,
            publish_failure: None,
            store_failure: None,
            auth_failure: None,
            redirect_failure: None,
            transport_failure: None,
            websocket_failure: None,
            tls_callback_failure: None,
            ordered_failure: None,
            recovery_failure: None,
            details: None,
            context: ErrorContext::default(),
            source: None,
        }
    }

    pub(crate) fn configuration(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Configuration, message)
    }

    pub(crate) fn sourced<E>(kind: ErrorKind, delivery: DeliveryStatus, error: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        let message: Arc<str> = Arc::from(error.to_string());
        let (code, retryable) = defaults(kind);
        Self {
            kind,
            code,
            retryable,
            delivery,
            message,
            broker_reason: None,
            configuration_revision: 0,
            flags: 0,
            publish_failure: None,
            store_failure: None,
            auth_failure: None,
            redirect_failure: None,
            transport_failure: None,
            websocket_failure: None,
            tls_callback_failure: None,
            ordered_failure: None,
            recovery_failure: None,
            details: None,
            context: ErrorContext::default(),
            source: Some(Arc::new(error)),
        }
    }

    #[must_use]
    pub const fn ordered_disconnect_failure(&self) -> Option<crate::OrderedDisconnectFailure> {
        self.ordered_failure
    }

    pub(crate) const fn with_ordered_failure(
        mut self,
        failure: crate::OrderedDisconnectFailure,
    ) -> Self {
        self.ordered_failure = Some(failure);
        self.retryable = false;
        self
    }

    #[must_use]
    pub const fn publish_failure(&self) -> Option<crate::PublishFailure> {
        self.publish_failure
    }

    pub(crate) const fn with_publish_failure(mut self, failure: crate::PublishFailure) -> Self {
        self.publish_failure = Some(failure);
        self
    }

    #[must_use]
    pub const fn tls_callback_failure(&self) -> Option<crate::TlsCallbackFailure> {
        self.tls_callback_failure
    }

    pub(crate) fn tls_callback(failure: crate::TlsCallbackFailure) -> Self {
        let mut error = Self::new(ErrorKind::Tls, failure.to_string());
        error.tls_callback_failure = Some(failure);
        error.retryable = failure.retryable();
        error
    }

    pub(crate) fn websocket(failure: crate::WebSocketHandshakeFailure) -> Self {
        let mut error = Self::new(
            if failure == crate::WebSocketHandshakeFailure::Timeout {
                ErrorKind::Timeout
            } else {
                ErrorKind::Network
            },
            failure.to_string(),
        );
        error.code = ErrorCode::WebSocketHandshake;
        error.websocket_failure = Some(failure);
        error.retryable = failure.retryable();
        error
    }

    #[must_use]
    pub const fn websocket_failure(&self) -> Option<crate::WebSocketHandshakeFailure> {
        self.websocket_failure
    }

    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Structured terminal persistence failure, independent of diagnostic text.
    #[must_use]
    #[cfg(not(feature = "file-session-store"))]
    pub const fn store_failure(&self) -> Option<crate::StoreFailure> {
        match self.store_failure {
            Some(code) => crate::StoreFailure::from_code(code.get()),
            None => None,
        }
    }

    /// Structured terminal persistence failure, including redacted file-store evidence.
    #[must_use]
    #[cfg(feature = "file-session-store")]
    pub fn store_failure(&self) -> Option<crate::StoreFailure> {
        if let Some(file) = self.details.as_ref().and_then(|d| d.file) {
            return Some(crate::StoreFailure::File(file));
        }
        crate::StoreFailure::from_code(self.store_failure?.get())
    }

    #[cfg(not(feature = "file-session-store"))]
    pub(crate) const fn with_store_failure(mut self, failure: crate::StoreFailure) -> Self {
        self.store_failure = std::num::NonZeroU8::new(failure.code());
        self
    }

    #[cfg(feature = "file-session-store")]
    pub(crate) fn with_store_failure(mut self, failure: crate::StoreFailure) -> Self {
        self.store_failure = std::num::NonZeroU8::new(failure.code());
        let file = match failure {
            crate::StoreFailure::File(file) => Some(file),
            _ => None,
        };
        if file.is_some() || self.details.as_ref().is_some_and(|d| d.file.is_some()) {
            Arc::make_mut(self.details.get_or_insert_with(Default::default)).file = file;
        }
        self
    }

    pub(crate) fn store(failure: crate::StoreFailure) -> Self {
        Self::new(ErrorKind::Persistence, failure.to_string()).with_store_failure(failure)
    }

    #[must_use]
    pub const fn auth_failure(&self) -> Option<crate::AuthFailure> {
        self.auth_failure
    }

    pub(crate) fn auth(failure: crate::AuthFailure) -> Self {
        let mut error = Self::new(ErrorKind::Authentication, failure.to_string());
        error.auth_failure = Some(failure);
        error
    }

    #[must_use]
    pub const fn redirect_failure(&self) -> Option<crate::RedirectFailure> {
        self.redirect_failure
    }

    pub(crate) fn redirect(failure: crate::RedirectFailure) -> Self {
        let mut error = Self::new(ErrorKind::Network, "broker redirect failed");
        error.redirect_failure = Some(failure);
        error.retryable = false;
        error
    }

    /// A freshly mapped target can carry native and file-store details, but
    /// never reconnect exhaustion. Move its shared record without reallocation.
    pub(crate) fn with_redirect_target(mut self, target: Self) -> Self {
        debug_assert!(target.reconnect_exhaustion().is_none());
        self.tls_callback_failure = target.tls_callback_failure;
        self.transport_failure = target.transport_failure;
        self.store_failure = target.store_failure;
        self.flags |= target.flags & SOURCE_TRUNCATED;
        self.details = target.details;
        self
    }

    #[must_use]
    pub const fn transport_failure(&self) -> Option<crate::TransportFailure> {
        self.transport_failure
    }

    pub(crate) fn transport(failure: crate::TransportFailure) -> Self {
        let mut error = Self::new(
            if failure == crate::TransportFailure::Timeout {
                ErrorKind::Timeout
            } else {
                ErrorKind::Network
            },
            failure.to_string(),
        );
        error.transport_failure = Some(failure);
        error.retryable = failure.retryable();
        error
    }

    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    #[must_use]
    pub const fn retryable(&self) -> bool {
        self.retryable
    }

    #[must_use]
    pub const fn delivery_status(&self) -> DeliveryStatus {
        self.delivery
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Origin configuration selected by the connection associated with this failure.
    #[must_use]
    pub const fn configuration_revision(&self) -> Option<u64> {
        if self.flags & HAS_CONFIGURATION_REVISION != 0 {
            Some(self.configuration_revision)
        } else {
            None
        }
    }

    pub(crate) fn with_configuration_revision(mut self, revision: Option<u64>) -> Self {
        if self.origin_captured() {
            return self;
        }
        self.flags = (self.flags & !HAS_CONFIGURATION_REVISION)
            | if revision.is_some() {
                HAS_CONFIGURATION_REVISION
            } else {
                0
            };
        self.configuration_revision = revision.unwrap_or_default();
        self
    }

    /// Numeric MQTT reason code when the broker explicitly rejected an operation.
    #[must_use]
    pub const fn broker_reason(&self) -> Option<u8> {
        self.broker_reason
    }

    #[must_use]
    pub const fn with_delivery(mut self, delivery: DeliveryStatus) -> Self {
        self.delivery = delivery;
        self
    }

    #[must_use]
    pub const fn recovery_failure(&self) -> Option<crate::RecoveryFailure> {
        self.recovery_failure
    }

    #[must_use]
    pub(crate) const fn with_recovery_failure(mut self, failure: crate::RecoveryFailure) -> Self {
        self.recovery_failure = Some(failure);
        self
    }

    #[must_use]
    pub const fn with_code(mut self, code: ErrorCode) -> Self {
        self.code = code;
        self
    }

    #[must_use]
    pub const fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    #[must_use]
    pub(crate) const fn with_broker_reason(mut self, reason: u8) -> Self {
        self.broker_reason = Some(reason);
        self.code = ErrorCode::BrokerRejected;
        self.retryable = false;
        self
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.kind)
            .field("code", &self.code)
            .field("retryable", &self.retryable)
            .field("delivery", &self.delivery)
            .field("message", &self.message)
            .field("broker_reason", &self.broker_reason)
            .field("publish_failure", &self.publish_failure)
            .field("store_failure", &self.store_failure())
            .field("auth_failure", &self.auth_failure)
            .field("redirect_failure", &self.redirect_failure)
            .field("transport_failure", &self.transport_failure)
            .field("websocket_failure", &self.websocket_failure)
            .field("tls_callback_failure", &self.tls_callback_failure)
            .field("ordered_failure", &self.ordered_failure)
            .field("context", &self.context)
            .field("native_failure", &self.native_failure())
            .finish_non_exhaustive()
    }
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    #[must_use]
    pub const fn context(&self) -> ErrorContext {
        self.context
    }
    pub(crate) fn with_context(mut self, context: ErrorContext) -> Self {
        if !self.origin_captured() {
            self.context.protocol = self.context.protocol.or(context.protocol);
            self.context.phase = self.context.phase.or(context.phase);
            self.context.generation = self.context.generation.or(context.generation);
        }
        self.context.operation_id = self.context.operation_id.or(context.operation_id);
        self
    }
    pub(crate) fn with_operation(self, operation_id: crate::OperationId) -> Self {
        self.with_context(ErrorContext {
            operation_id: Some(operation_id),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;

    use super::{DeliveryStatus, Error, ErrorKind};

    #[test]
    fn absent_native_details_and_origin_capture_allocate_no_detail_record() {
        let error = Error::new(ErrorKind::Network, "plain")
            .with_native_failure(None)
            .capture_origin();
        assert!(error.details.is_none());
        assert!(error.diagnostic_copy().details.is_none());
    }

    #[test]
    fn diagnostic_copy_drops_opaque_source_owners_and_free_form_text() {
        #[derive(Debug)]
        struct Owner(std::sync::Arc<()>);
        impl std::fmt::Display for Owner {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let _ = &self.0;
                formatter.write_str("secret callback text")
            }
        }
        impl std::error::Error for Owner {}
        let token = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&token);
        let original = Error::sourced(ErrorKind::Network, DeliveryStatus::Ambiguous, Owner(token));
        let copied = original.diagnostic_copy();
        drop(original);
        assert!(weak.upgrade().is_none());
        assert!(copied.source().is_none());
        assert_eq!(copied.code().as_str(), copied.message());
        assert_eq!(copied.delivery_status(), DeliveryStatus::Ambiguous);
    }

    #[test]
    fn sourced_error_preserves_display_and_source_chain() {
        let error = Error::sourced(
            ErrorKind::Network,
            DeliveryStatus::Ambiguous,
            io::Error::new(io::ErrorKind::ConnectionReset, "connection reset"),
        );

        assert_eq!(error.to_string(), "connection reset");
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("connection reset")
        );
    }
}
