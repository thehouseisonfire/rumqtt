//! Owned, protocol-neutral support for native language wrappers.
//!
//! This crate is implementation infrastructure. It deliberately exposes Rust
//! values rather than a stable foreign-function ABI.

// Proving Send for the boxed driver requires checking its nested async futures.
#![recursion_limit = "256"]

mod acknowledgement;
pub use acknowledgement::{AcknowledgementProtocolOptions, V5AcknowledgementOptions};
mod auth;
mod scram;
pub use auth::{
    AsyncAuthChallenge, AsyncAuthenticator, AsyncAuthenticatorConfig, AuthAction, AuthChallenge,
    AuthContext, AuthEvent, AuthExchange, AuthFailure, AuthFuture, AuthOutcome, AuthProperties,
    AuthStage, Authenticator, AuthenticatorConfig,
};
pub use scram::ScramConfig;
mod backend;
mod native_failure;
pub use native_failure::{
    NativeFailureCode, NativeFailureDetails, NativeFailureDomain, NativeFailureQuantity,
    NativeIoKind, NativeOsDomain,
};
mod command;
mod completion;
mod config;
mod configuration_update;
pub use configuration_update::{
    ActivationState, BrokerCredentials, ConfigurationSnapshot, ConfigurationUpdateReceipt,
    ConnectionProfileSummary, FieldUpdate, MAX_CONFIGURATION_UPDATE_BYTES,
    MAX_PENDING_CONFIGURATION_BYTES, MAX_PENDING_CONFIGURATION_UPDATES, RuntimeConfigUpdate,
    RuntimeTuning,
};
pub use rumqttc_core::{AttemptOutcome, ConnectionObservationSnapshot, ConnectionRoute};
mod connection;
mod diagnostics;
pub use diagnostics::{
    BatchingDiagnostics, ClientDiagnosticsSnapshot, NativeDiagnosticsSnapshot, OutboundDiagnostics,
    QueueDiagnostics, RedirectDiagnostics, SessionDiagnostics,
};
mod error;
mod event;
mod execution;
pub use execution::{ExecutionContext, ExecutionOptions, ExecutionState, blocking_wait_allowed};
mod logging;
pub use logging::{
    LogField, LogFilter, LogLevel, LogRecord, LogSink, LogValue, LoggingContext, LoggingFlush,
    LoggingOptions, LoggingRegistration, LoggingState, LoggingStatistics, MAX_LOG_FIELDS,
    MAX_LOG_MESSAGE_BYTES, MAX_LOG_RECORD_BYTES, MAX_LOG_TEXT_BYTES,
};
mod handle;
mod observation;
mod operations;
pub use observation::{
    ObservationProperties, PacketDirection, PacketKind, ProtocolObservation,
    ProtocolObservationSelection,
};
mod pending_admission;
pub use pending_admission::{
    PendingAdmissionHandle, PendingAdmissionLimits, PendingAdmissionOutcome,
    PendingAdmissionReservation, PendingAdmissionSnapshot,
};
mod ordered;
pub use ordered::{OrderedDisconnectFailure, OrderedShutdownDiagnostics, OrderedShutdownPhase};
mod protocol;
mod publish;
pub use publish::{
    PublishAdmissionPolicy, PublishBudgetLimits, PublishBudgetSnapshot, PublishFailure,
};
mod proxy;
mod reconnect;
pub use reconnect::decision::{RetryContext, RetryDecision, RetryDecisionConfig, RetryResponder};
mod recovery;
pub use recovery::{RecoveryFailure, RecoveryPhase, RecoverySnapshot};
mod redirect;
pub use reconnect::{
    ReconnectConfig, ReconnectDiagnostics, ReconnectExhaustion, ReconnectJitter, ReconnectPhase,
    ReconnectPolicy, ReconnectStopReason, RetryBudget,
};
#[cfg(feature = "readiness")]
pub mod readiness;
mod runtime;
pub mod rust_session_store;
mod session;
mod shutdown;
mod transport;
pub use redirect::{
    AsyncRedirectAuthority, AsyncRedirectAuthorityConfig, MAX_REDIRECT_REFERENCES,
    MAX_REDIRECT_REQUEST_BYTES, MAX_REDIRECT_RESPONSE_BYTES, RedirectAuthority,
    RedirectAuthorityConfig, RedirectClientId, RedirectDecisionFailure, RedirectEvent,
    RedirectFailure, RedirectFuture, RedirectPolicy, RedirectReason, RedirectReference,
    RedirectRequest, RedirectResponse, RedirectScheme, RedirectSession, RedirectSource,
    RedirectTargetConfig, SrvFailure, SrvFuture, SrvRecord, SrvResolver, SrvResolverConfig,
};
pub use session::{
    BrokerSessionResumePolicy, SessionCheckpoint, SessionPresentMismatchPolicy, SessionStore,
    SessionStoreConfig, SessionStoreKey, StoreFailure, StoreFuture,
};
pub use transport::{
    IoFuture as TransportIoFuture, NetworkHandling, OwnedIo as TransportIo, TransportConnection,
    TransportConnector, TransportConnectorConfig, TransportFailure, TransportFuture, TransportMode,
    TransportRequest,
};
mod validation;
mod websocket;
mod will;
pub use proxy::{ProxyConfig, ProxyCredentials};
pub use websocket::{
    MAX_WEBSOCKET_BYTES, MAX_WEBSOCKET_EDITS, MAX_WEBSOCKET_HEADERS, MAX_WEBSOCKET_PATH,
    WebSocketHandshake, WebSocketHandshakeConfig, WebSocketHandshakeFailure,
    WebSocketHandshakeFuture, WebSocketHandshakeRequest, WebSocketHandshakeResponse,
    WebSocketHeader, WebSocketRequestHeader,
};

pub use command::{
    Command, DisconnectProtocolOptions, PublishCommand, PublishProtocolOptions, SubscribeCommand,
    SubscribeProtocolOptions, Subscription, SubscriptionProtocolOptions, UnsubscribeCommand,
    UnsubscribeProtocolOptions, V5DisconnectOptions, V5OutgoingPublishProperties,
    V5RetainForwardRule, V5SubscribeProperties, V5SubscriptionOptions, V5UnsubscribeProperties,
};
pub use completion::{
    AcknowledgementKind, AcknowledgementProperties, Admission, BrokerAcknowledgement, BrokerReason,
    Completion, CompletionHandle, CompletionWaitOutcome, PublishCompletion, SubscribeCompletion,
    SubscribeResult, TerminalOutcome, UnsubscribeCompletion, UnsubscribeResult,
};
mod tls_advanced;
pub use tls_advanced::*;
mod tls;
pub use tls::{MAX_TLS_PINS, TlsCapabilities, TlsPin, TlsPinTarget, TlsVersionPolicy};

pub use config::{
    AckMode, BrokerTarget, ClientConfig, CommonConfig, IncomingPacketLimit, NetworkConfig,
    ProtocolConfig, SecretBytes, TlsBackend, TlsClientIdentity, TlsConfig, TlsRootPolicy,
    TopicAliasPolicy, TransportConfig, V4Config, V5Config, V5ConnectProperties,
};
pub use connection::{ConnectionHandle, ConnectionResult, ConnectionWaitOutcome};
pub use error::{DeliveryStatus, Error, ErrorCode, ErrorContext, ErrorKind, Result};
pub use event::{
    AckToken, ConnAckDetails, ConnAckDiagnostic, ConnAckSessionDiagnostics, ConnectionPhase,
    DiagnosticsSnapshot, IncomingPublish, OutgoingActivity, OutgoingEvent, V5ConnAckProperties,
    V5IncomingPublishProperties, WrapperEvent,
};
pub use handle::ClientHandle;
pub use protocol::{OperationId, ProtocolVersion, QoS};
/// Internal bridge for foreign callbacks that must obey managed wait restrictions.
#[doc(hidden)]
pub use runtime::with_host_callback;
pub use runtime::{EventConsumer, NativeClient, NativeClientCloser};
pub use shutdown::LifecycleState;
pub use will::{LastWillConfig, LastWillProtocolOptions, V5WillProperties};

#[cfg(feature = "file-session-store")]
mod file_store;
#[cfg(feature = "file-session-store")]
pub use file_store::{
    FileStore, FileStoreClientLease, FileStoreContext, FileStoreContextOptions, FileStoreError,
    FileStoreFailure, FileStoreInspection, FileStoreOperation, FileStoreOptions, FileStoreResult,
    FileStoreValue,
};
