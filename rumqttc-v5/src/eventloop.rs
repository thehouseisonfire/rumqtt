use super::framed::{IncomingFrame, Network, ReadBatch, ReadBatchError, ReadBatchOutcome};
use super::mqttbytes::v5::{
    ConnAck, Connect, ConnectProperties, Disconnect, DisconnectReasonCode, Packet, Publish,
    Subscribe, Unsubscribe,
};
use super::state::UnsupportedBrokerCapability;
use super::{Incoming, MqttOptions, MqttState, Outgoing, Request, StateError, Transport};
use crate::framed::AsyncReadWrite;
use crate::notice::{
    AuthNoticeTx, PublishNoticeTx, PublishResult, SubscribeNoticeTx, TrackedNoticeTx,
    UnsubscribeNoticeError, UnsubscribeNoticeTx,
};
use crate::publish_admission::ManagedPublishAdmission;
use crate::session::{PersistedSession, SessionRestoreError, SessionStore, SessionStoreError};
use crate::{AuthEvent, NoticeFailureReason, PublishNoticeError, SubscribeNoticeError};
use crate::{
    Broker, RedirectClientId, RedirectContext, RedirectDecision, RedirectError, RedirectFailure,
    RedirectOutcome, RedirectReason, RedirectSession, RedirectSource, RedirectTargetProfile,
    parse_server_references,
    redirect::{normalized_broker_key, normalized_profile_key},
    srv::{MAX_SRV_TARGETS, ResolvedSrvTarget, SrvAnswerError, prepare_srv_targets},
};
use futures_util::FutureExt;
use rumqttc_core::ack_submissions::{AckDelivery, AckSubmissions, PendingManualQos2};

#[cfg(not(feature = "ordered-shutdown"))]
use flume::{Receiver, Sender, bounded, unbounded};

#[cfg(feature = "ordered-shutdown")]
use rumqttc_core::admission::{Receiver, Sender, bounded, unbounded};

use rumqttc_core::{
    OutboundScheduler, RequestClass, RequestReadiness, ScheduledRequest, SchedulerScan,
    socket_address,
};
use tokio::select;
use tokio::time::{self, Instant, Sleep, error::Elapsed};

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
#[cfg(feature = "ordered-shutdown")]
#[path = "eventloop_disconnect.rs"]
mod ordered_disconnect;

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use super::mqttbytes::v5::ConnectReturnCode;

#[cfg(feature = "custom-tls")]
use crate::tls;

#[cfg(unix)]
use {std::path::Path, tokio::net::UnixStream};

#[cfg(feature = "websocket")]
use {
    crate::websockets::WsAdapter,
    crate::websockets::{UrlError, split_url, validate_response_headers},
    async_tungstenite::tungstenite::client::IntoClientRequest,
    http::HeaderValue,
};

#[cfg(all(feature = "custom-tls", feature = "websocket"))]
use crate::websockets::split_url_with_default_port;

#[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
use crate::proxy::ProxyError;

enum PollReady {
    Closed,
    Immediate(RequestEnvelope),
    Control(RequestEnvelope),
    ControlSnapshot,
    Request(Result<RequestEnvelope, ConnectionError>),
    Network(IncomingFrame),
    KeepAlive,
}

// Bound normal and control request bursts without probing an idle socket for every request.
const MAX_REQUEST_BURST: u8 = 8;
const MAX_REPLAY_ADMISSIONS_PER_TURN: usize = 128;

#[derive(Clone, Copy)]
enum PollSource {
    Request(u8),
    Network,
    KeepAlive,
}

impl Default for PollSource {
    fn default() -> Self {
        Self::Request(MAX_REQUEST_BURST)
    }
}

impl PollSource {
    const fn after_ready(self) -> Self {
        match self {
            Self::Request(remaining) if remaining > 1 => Self::Request(remaining - 1),
            _ => self.next(),
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Request(_) => Self::Network,
            Self::Network => Self::KeepAlive,
            Self::KeepAlive => Self::Request(MAX_REQUEST_BURST),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayDelay {
    Apply,
    Skip,
    RedirectControl,
    DeferredControl { buffered_requests_eligible: bool },
}

impl ReplayDelay {
    const fn needs_alias_repair(self) -> bool {
        matches!(self, Self::Skip | Self::DeferredControl { .. })
    }
}

#[derive(Debug)]
pub struct RequestEnvelope {
    pub(crate) request: Request,
    pub(crate) notice: Option<TrackedNoticeTx>,
    pub(crate) replay: bool,
    replay_delay: ReplayDelay,
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) meta: crate::disconnect::RequestMeta,
}

impl RequestEnvelope {
    // Admission can precede a session reset or redirect without the request
    // ever reaching normal dispatch. Observe the failure even in that case.
    fn into_discard_notice(
        self,
        #[cfg(feature = "ordered-shutdown")] ledger: &Arc<crate::disconnect::Ledger>,
    ) -> Option<TrackedNoticeTx> {
        #[cfg(feature = "ordered-shutdown")]
        {
            ledger.observe_publish(&self.request, self.notice)
        }
        #[cfg(not(feature = "ordered-shutdown"))]
        {
            self.notice
        }
    }

    fn from_clean(clean: crate::state::CleanRequest) -> Self {
        Self::from_parts_with_replay(clean.request, clean.notice, clean.replay)
    }

    const fn from_parts_with_replay(
        request: Request,
        notice: Option<TrackedNoticeTx>,
        replay: bool,
    ) -> Self {
        Self {
            request,
            notice,
            replay,
            replay_delay: ReplayDelay::Apply,
            #[cfg(feature = "ordered-shutdown")]
            meta: crate::disconnect::RequestMeta::new(),
        }
    }

    pub(crate) const fn plain(request: Request) -> Self {
        Self::from_parts_with_replay(request, None, false)
    }

    pub(crate) fn submitted(
        request: Request,
        acknowledgements: &Weak<AckSubmissions>,
        delivery: Option<AckDelivery>,
    ) -> Self {
        let mut envelope = Self::plain(request);
        let pkid = match &envelope.request {
            Request::PubAck(ack) => ack.pkid,
            Request::PubRec(rec) => rec.pkid,
            _ => return envelope,
        };
        envelope.notice = acknowledgements.upgrade().map(|registry| {
            TrackedNoticeTx::AckSubmission(Box::new(registry.register(pkid, delivery)))
        });
        envelope
    }

    fn is_stale_ack(&self) -> bool {
        matches!(&self.notice, Some(TrackedNoticeTx::AckSubmission(ack)) if ack.is_stale())
    }

    pub(crate) const fn plain_replay(request: Request) -> Self {
        Self::from_parts_with_replay(request, None, true)
    }

    pub(crate) const fn tracked_publish(publish: Publish, notice: PublishNoticeTx) -> Self {
        Self::from_parts_with_replay(
            Request::Publish(publish),
            Some(TrackedNoticeTx::Publish(notice)),
            false,
        )
    }

    pub(crate) const fn tracked_subscribe(subscribe: Subscribe, notice: SubscribeNoticeTx) -> Self {
        Self::from_parts_with_replay(
            Request::Subscribe(subscribe),
            Some(TrackedNoticeTx::Subscribe(notice)),
            false,
        )
    }

    pub(crate) const fn tracked_unsubscribe(
        unsubscribe: Unsubscribe,
        notice: UnsubscribeNoticeTx,
    ) -> Self {
        Self::from_parts_with_replay(
            Request::Unsubscribe(unsubscribe),
            Some(TrackedNoticeTx::Unsubscribe(notice)),
            false,
        )
    }

    pub(crate) const fn tracked_auth(
        auth: super::mqttbytes::v5::Auth,
        notice: AuthNoticeTx,
    ) -> Self {
        Self::from_parts_with_replay(
            Request::Auth(auth),
            Some(TrackedNoticeTx::Auth(notice)),
            false,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestChannelCapacity {
    Bounded(usize),
    Unbounded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchControl {
    Continue,
    Stop,
}

struct PendingDisconnect {
    disconnect: super::mqttbytes::v5::Disconnect,
    deadline: Option<Instant>,
}

impl PendingDisconnect {
    fn new(disconnect: super::mqttbytes::v5::Disconnect, timeout: Option<Duration>) -> Self {
        Self {
            disconnect,
            deadline: timeout.map(|timeout| Instant::now() + timeout),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionCheckpointAction {
    Save,
    ApplySessionExpiry(Option<u32>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionStoreResetAction {
    Keep,
    Clear,
    Expire,
}

/// Keep filtered work local to this connection attempt until CONNACK tells us
/// whether the broker still owns the session. Dropping the attempt permits a reload.
enum SessionLoad {
    Ready,
    Filtered {
        store: Arc<dyn SessionStore>,
        key: crate::SessionStoreKey,
        replay: PreparedReplay,
    },
    Unreplayable(SessionRestoreError),
}

/// Reservations are released automatically if the checkpoint save fails or
/// is cancelled. No replay request is visible until the save succeeds.
struct PreparedReplay {
    session: PersistedSession,
    #[cfg(feature = "bounded-publish")]
    reservations: Option<Vec<crate::publish_budget::PublishReservation>>,
}

impl PreparedReplay {
    async fn save_filtered(
        self,
        store: &dyn SessionStore,
        key: &crate::SessionStoreKey,
    ) -> Result<Self, ConnectionError> {
        #[cfg(feature = "owned-session-store")]
        {
            let mut prepared = self;
            let session = Arc::new(prepared.session);
            store
                .save_shared(key, Arc::clone(&session))
                .await
                .map_err(ConnectionError::SessionStore)?;
            // A backend that retains the snapshot may force a copy, but only
            // after a successful save and never while preparing the checkpoint.
            prepared.session = Arc::unwrap_or_clone(session);
            Ok(prepared)
        }
        #[cfg(not(feature = "owned-session-store"))]
        {
            store
                .save(key, &self.session)
                .await
                .map_err(ConnectionError::SessionStore)?;
            Ok(self)
        }
    }
}

struct SessionSave(
    Option<(
        Arc<dyn SessionStore>,
        crate::SessionStoreKey,
        PersistedSession,
    )>,
);

impl SessionSave {
    async fn save(self) -> Result<bool, ConnectionError> {
        let Some((store, key, session)) = self.0 else {
            return Ok(false);
        };

        #[cfg(feature = "owned-session-store")]
        store
            .save_owned(&key, session)
            .await
            .map_err(ConnectionError::SessionStore)?;
        #[cfg(not(feature = "owned-session-store"))]
        store
            .save(&key, &session)
            .await
            .map_err(ConnectionError::SessionStore)?;
        Ok(true)
    }
}

/// Critical errors during eventloop polling
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[cfg(feature = "session-recovery")]
    #[error("session recovery requires an owner transition")]
    SessionRecoveryPending,
    #[cfg(feature = "session-recovery")]
    #[error("session recovery identity changed or transition is unavailable")]
    SessionRecoveryInvalid,
    #[cfg(feature = "ordered-shutdown")]
    #[error("Ordered shutdown failed: {0}")]
    OrderedDisconnect(#[from] crate::DisconnectNoticeError),

    #[error("Mqtt state: {0}")]
    MqttState(#[from] StateError),
    #[error("Connection timeout")]
    Timeout(#[from] Elapsed),
    #[error("Graceful disconnect timed out before outbound protocol state drained")]
    DisconnectTimeout,
    #[cfg(feature = "websocket")]
    #[error("Websocket: {0}")]
    Websocket(#[from] async_tungstenite::tungstenite::error::Error),
    #[cfg(feature = "websocket")]
    #[error("Websocket Connect: {0}")]
    WsConnect(#[from] http::Error),
    #[cfg(feature = "custom-tls")]
    #[error("TLS: {0}")]
    Tls(#[from] tls::Error),
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
    #[error("Connection refused, return code: `{0:?}`")]
    ConnectionRefused(ConnectReturnCode),
    #[error(transparent)]
    Redirect(#[from] RedirectError),
    #[error("Expected ConnAck packet, received: {0:?}")]
    NotConnAck(Box<Packet>),
    #[error("Broker replied with session_present={session_present} for clean_start={clean_start}")]
    SessionStateMismatch {
        clean_start: bool,
        session_present: bool,
    },
    #[error("MQTT session store error: {0}")]
    SessionStore(#[source] SessionStoreError),
    #[error("MQTT persisted session restore error: {0}")]
    SessionRestore(#[from] SessionRestoreError),
    #[error("Broker target is incompatible with the selected transport")]
    BrokerTransportMismatch,
    /// All request senders have been dropped. Use `AsyncClient::disconnect` for MQTT-level
    /// graceful shutdown with a DISCONNECT packet.
    #[error("Requests done")]
    RequestsDone,
    #[error("Auth processing error")]
    AuthProcessingError,
    #[cfg(feature = "websocket")]
    #[error("Invalid Url: {0}")]
    InvalidUrl(#[from] UrlError),
    #[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
    #[error("Proxy Connect: {0}")]
    Proxy(#[from] ProxyError),
    #[cfg(feature = "websocket")]
    #[error("Websocket response validation error: {0}")]
    ResponseValidation(#[from] crate::websockets::ValidationError),
    #[cfg(feature = "websocket")]
    #[error("Websocket request modifier failed: {0}")]
    RequestModifier(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// A checkpoint key is unique only within one store. A weak reference lets
/// pending clears outlive a redirect without keeping its store alive.
#[derive(Clone)]
struct SessionIdentity {
    key: crate::SessionStoreKey,
    store: Option<std::sync::Weak<dyn SessionStore>>,
}

impl SessionIdentity {
    fn new(options: &MqttOptions) -> Self {
        Self::with_key(options, options.session_store_key())
    }

    fn with_key(options: &MqttOptions, key: crate::SessionStoreKey) -> Self {
        Self {
            key,
            store: options.session_store.as_ref().map(Arc::downgrade),
        }
    }

    fn matches(&self, options: &MqttOptions) -> bool {
        self.key.client_id() == options.client_id
            && self.key.scope() == options.session_store_scope()
            && match (&self.store, &options.session_store) {
                (None, None) => true,
                (Some(owner), Some(store)) => owner.ptr_eq(&Arc::downgrade(store)),
                _ => false,
            }
    }
}

/// Pending work belongs to an identity even if CONNECT or a checkpoint save
/// is cancelled. Only installed state can justify accepting a resumed session.
enum SessionOwnership {
    Provisional {
        identity: SessionIdentity,
        // Payloads and reservations belong to the CONNECT attempt, but an
        // ordered shutdown must still account for them after cancellation.
        #[cfg(feature = "ordered-shutdown")]
        publishes: ordered_disconnect::ReplayPublishes,
    },
    // Installed from a durable checkpoint, awaiting confirmation by CONNACK.
    // A redirect refusal leaves this checkpoint available for a fresh load.
    Restored(SessionIdentity),
    Installed(SessionIdentity),
}

impl SessionOwnership {
    fn provisional(options: &MqttOptions) -> Self {
        Self::Provisional {
            identity: SessionIdentity::new(options),
            #[cfg(feature = "ordered-shutdown")]
            publishes: ordered_disconnect::ReplayPublishes::new(),
        }
    }

    const fn identity(&self) -> &SessionIdentity {
        match self {
            Self::Provisional { identity, .. }
            | Self::Restored(identity)
            | Self::Installed(identity) => identity,
        }
    }

    const fn installed(&self) -> Option<&SessionIdentity> {
        match self {
            Self::Provisional { .. } => None,
            Self::Restored(identity) | Self::Installed(identity) => Some(identity),
        }
    }

    #[cfg(feature = "ordered-shutdown")]
    fn has_provisional_replay(&self) -> bool {
        matches!(self, Self::Provisional { publishes, .. } if !publishes.is_empty())
    }
}

// A clear can outlive the attempt and even a redirect rollback. Return the
// identity actually cleared, independently of the current connection options.
type DeferredCheckpoint =
    Pin<Box<dyn Future<Output = Result<Option<SessionIdentity>, ConnectionError>> + Send>>;

#[derive(Default)]
struct SessionStoreState {
    // Store futures are Send but need not be Sync. Preserve Connection's
    // Sync guarantee using exclusive access only, without taking a lock.
    deferred: Option<std::sync::Mutex<DeferredCheckpoint>>,
    /// Whether the current session has been checked for a checkpoint.
    loaded: bool,
    pending_clears: Vec<SessionIdentity>,
}

impl SessionStoreState {
    fn clear_pending(&self, options: &MqttOptions) -> bool {
        self.pending_clears
            .iter()
            .any(|clear| clear.matches(options))
    }

    fn require_clear(&mut self, options: &MqttOptions) {
        if options.session_store.is_none() {
            return;
        }
        self.pending_clears.retain(|clear| {
            clear
                .store
                .as_ref()
                .is_some_and(|store| store.strong_count() != 0)
        });
        if !self.clear_pending(options) {
            self.pending_clears.push(SessionIdentity::new(options));
        }
    }

    fn defer(&mut self, checkpoint: DeferredCheckpoint) {
        debug_assert!(self.deferred.is_none());
        self.deferred = Some(std::sync::Mutex::new(checkpoint));
    }

    fn defer_clear(&mut self, options: &MqttOptions) {
        let Some(store) = options.session_store() else {
            return;
        };
        self.require_clear(options);
        let identity = SessionIdentity::new(options);
        self.defer(Box::pin(async move {
            store
                .clear(&identity.key)
                .await
                .map_err(ConnectionError::SessionStore)?;
            Ok(Some(identity))
        }));
    }

    async fn finish_deferred(&mut self) -> Result<(), ConnectionError> {
        let Some(checkpoint) = self.deferred.as_mut() else {
            return Ok(());
        };
        let result = checkpoint
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .await;
        self.deferred = None;
        if let Some(cleared) = result? {
            self.pending_clears.retain(|pending| {
                pending.key != cleared.key
                    || !matches!((&pending.store, &cleared.store), (Some(a), Some(b)) if a.ptr_eq(b))
            });
        }
        Ok(())
    }

    // Give a ready store a chance to clear immediately. The handshake error
    // takes priority, so even a synchronous cleanup error belongs to the next poll.
    fn start_deferred(&mut self) {
        if let Some(Err(error)) = self.finish_deferred().now_or_never() {
            self.defer(Box::pin(std::future::ready(Err(error))));
        }
    }

    fn checkpoint_updated(&mut self, options: &MqttOptions) {
        self.loaded = true;
        self.pending_clears.retain(|clear| !clear.matches(options));
    }
}

/// Observation-only snapshot of an [`EventLoop`].
///
/// The fields are read sequentially while [`EventLoop::diagnostics`] runs. Internal event-loop
/// state cannot change during the call, but request-channel producers can change the channel
/// lengths concurrently, so the channel lengths are observational and do not form a transactional
/// view. A snapshot describes one observation; it is not an event history.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventLoopDiagnostics {
    #[cfg(feature = "ordered-shutdown")]
    /// Ordered shutdown phase, or the existing admitted-work drain policy.
    pub shutdown_phase: crate::ShutdownPhase,

    #[cfg(feature = "ordered-shutdown")]
    /// Successful admission sequence of the process-local fence.
    pub disconnect_fence_sequence: Option<u64>,

    #[cfg(feature = "ordered-shutdown")]
    /// Absolute total shutdown deadline; never reset by reconnect.
    pub disconnect_deadline: Option<std::time::Instant>,

    #[cfg(feature = "ordered-shutdown")]
    /// Covered publishes in the local scheduler/replay queues only. Excludes
    /// channel backlog and in-flight state; this is not a completion count.
    pub ordered_local_queued_publishes: Option<usize>,

    /// Whether an MQTT transport has been established and its initial `CONNACK` accepted.
    ///
    /// This remains `true` while a graceful disconnect is draining and until a transport failure
    /// is detected. It does not probe the broker or guarantee that the transport is still usable.
    pub connected: bool,
    /// Whether a graceful disconnect has been requested and is waiting for outbound work to drain.
    pub disconnecting: bool,
    /// Whether disconnect processing has completed and further polling will return
    /// [`ConnectionError::RequestsDone`].
    pub disconnect_complete: bool,
    /// Request and replay queue depths observed by the event loop.
    pub queues: QueueDiagnostics,
    /// Outbound MQTT protocol state.
    pub outbound: crate::OutboundDiagnostics,
    /// Local persistent-session lifecycle state.
    pub session: SessionDiagnostics,
    /// Configured and effective event-loop batching limits.
    pub config: RuntimeConfigDiagnostics,
    /// MQTT 5 broker redirect lifecycle state.
    pub redirect: RedirectDiagnostics,
}

/// Queue lengths observed by an [`EventLoop`].
///
/// `pending_len` is the sum of `pending_replay_len` and `queued_len`; it must not be added to
/// those component fields. The receiver lengths can change immediately because cloned clients
/// can enqueue requests concurrently.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueDiagnostics {
    /// Requests retained for replay, including work recovered after a disconnect.
    pub pending_replay_len: usize,
    /// Requests admitted by the event loop but not yet passed to the MQTT state machine.
    pub queued_len: usize,
    /// Combined internal pending work: `pending_replay_len + queued_len`.
    pub pending_len: usize,
    /// Requests waiting in the normal client request channel.
    pub requests_rx_len: usize,
    /// Requests waiting in the control-request channel.
    pub control_requests_rx_len: usize,
    /// Immediate-disconnect requests waiting to be observed.
    pub immediate_disconnect_rx_len: usize,
}

/// Compatibility recovery observed on an accepted connection.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnAckDiagnostic {
    /// Broker state was resumed without matching local client state under the explicit compatibility policy.
    BrokerOnlySessionResume,
}

impl ConnAckDiagnostic {
    #[cfg(feature = "tracing")]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::BrokerOnlySessionResume => "broker_only_session_resume",
        }
    }
}

/// Raw broker session evidence and effective client session semantics.
///
/// Published only once connection establishment, including required durable
/// clearing, succeeds. Raw CONNACK events are never rewritten.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnAckSessionDiagnostics {
    /// Session Present exactly as received in the CONNACK.
    pub raw_session_present: bool,
    /// Whether the accepted connection effectively resumed a session.
    pub session_resumed: bool,
    /// Explicit compatibility recovery taken, if any.
    pub diagnostic: Option<ConnAckDiagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionDisposition {
    Fresh,
    Resumed,
}

#[derive(Clone, Copy, Debug)]
struct SessionReconciliation {
    disposition: SessionDisposition,
    diagnostic: Option<ConnAckDiagnostic>,
}

impl SessionReconciliation {
    const fn is_fresh(self) -> bool {
        matches!(self.disposition, SessionDisposition::Fresh)
    }

    const fn resumed_local_session(self) -> bool {
        !self.is_fresh()
            && !matches!(
                self.diagnostic,
                Some(ConnAckDiagnostic::BrokerOnlySessionResume)
            )
    }

    const fn diagnostics(self, raw_session_present: bool) -> ConnAckSessionDiagnostics {
        ConnAckSessionDiagnostics {
            raw_session_present,
            session_resumed: !self.is_fresh(),
            diagnostic: self.diagnostic,
        }
    }
}

/// Session-related event-loop diagnostics.
#[non_exhaustive]
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDiagnostics {
    /// Session semantics of the current accepted connection; absent while disconnected.
    pub connack: Option<ConnAckSessionDiagnostics>,
    /// Whether a durable session store is configured.
    pub session_store_configured: bool,
    /// Whether this event loop has loaded a session-store checkpoint.
    pub session_store_loaded: bool,
    /// Whether the current store and key require a clear before their checkpoint can load.
    pub session_store_clear_pending: bool,
    /// Whether retained local session state belongs to the currently configured client ID.
    ///
    /// This reports identity agreement only; it does not mean the broker resumed the session.
    pub local_session_state_matches_client_id: bool,
    /// Whether this connection resumed broker state without a matching restored local checkpoint.
    pub broker_only_session_resume: bool,
}

/// Runtime batching configuration observed by an [`EventLoop`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfigDiagnostics {
    /// Configured network read batch size. Zero selects adaptive batching.
    pub configured_read_batch_size: usize,
    /// Network read batch size the next read would use for the current connection state.
    pub effective_read_batch_size: usize,
    /// Maximum client requests admitted in one event-loop batch.
    pub max_request_batch: usize,
}

/// Observation-only MQTT 5 broker redirect state.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectDiagnostics {
    /// Approved advertised reference, before any SRV endpoint selection.
    pub selected_reference: Option<String>,
    pub policy_configured: bool,
    pub attempts: usize,
    pub attempt_limit: Option<usize>,
    pub visited_endpoints: usize,
    pub active: bool,
    pub target_established: bool,
    pub reason: Option<RedirectReason>,
    pub srv_owner: Option<String>,
    /// One-based position in the ordered SRV answer.
    pub srv_candidate_index: Option<usize>,
    pub srv_candidate_count: Option<usize>,
    /// Current normalized SRV target and port, formatted as an authority.
    pub srv_current_target: Option<String>,
}

struct ActiveRedirect {
    outcome: RedirectOutcome,
    profile: RedirectTargetProfile,
    previous_options: MqttOptions,
    previous_origin: bool,
    origin_session: Option<RedirectOriginSession>,
    // Survives isolated hops until rollback or a permanent move. A filtered
    // origin may have obligations even without an installed checkpoint.
    #[cfg(feature = "ordered-shutdown")]
    parked_publishes: ordered_disconnect::ReplayPublishes,
    // True while the live state still belongs to the origin. A redirect
    // during CONNECT has no successful CONNACK to reconcile yet.
    session_preserved: bool,
    established: bool,
    srv: Option<SrvRedirectState>,
}

enum SrvRedirectState {
    Unresolved { owner: String, query_name: String },
    Resolved(SrvConnectionPlan),
}

struct SrvConnectionPlan {
    owner: String,
    candidates: VecDeque<ResolvedSrvTarget>,
    candidate_count: usize,
    next_index: usize,
    current_index: Option<usize>,
    current: Option<ResolvedSrvTarget>,
    attempted: usize,
}

struct RedirectOriginSession {
    identity: SessionIdentity,
    checkpoint: PersistedSession,
    effective_session_expiry_interval: Option<u32>,
    broker_only_session_resume: bool,
    pending_qos2: Option<PendingManualQos2>,
}

struct PendingRedirectOriginQos2 {
    broker: Broker,
    transport: &'static str,
    deliveries: PendingManualQos2,
}

impl PendingRedirectOriginQos2 {
    fn matches(&self, options: &MqttOptions) -> bool {
        self.broker == *options.broker()
            && self.transport == options.transport().redirect_identity()
    }
}

enum PendingServerRedirect {
    HandshakeEvents(RedirectOutcome),
    DrainEvents(RedirectOutcome),
    Checkpoint(RedirectOutcome),
    // A dropped poll must never restart the callback or dial through a lost decision.
    #[cfg(feature = "async-redirect")]
    Interrupted(RedirectOutcome),
}

/// Eventloop with all the state of a connection
#[allow(clippy::struct_excessive_bools)]
pub struct EventLoop {
    #[cfg(feature = "session-recovery")]
    recovery: Arc<rumqttc_core::session_recovery::SessionRecoveryGate>,
    /// Options of the current mqtt connection
    pub options: MqttOptions,
    connection_observation: Option<crate::ConnectionObservation>,
    configuration_origin: bool,
    /// Current state of the connection
    pub state: MqttState,
    /// Flow-controlled publish request stream.
    requests_rx: Receiver<RequestEnvelope>,
    /// Control request stream.
    control_requests_rx: Receiver<RequestEnvelope>,
    /// Narrow immediate shutdown stream.
    immediate_disconnect_rx: Receiver<RequestEnvelope>,
    /// Internal request sender retained for compatibility in `EventLoop::new`.
    /// This is intentionally dropped in the client builder path.
    _requests_tx: Option<Sender<RequestEnvelope>>,
    _control_requests_tx: Option<Sender<RequestEnvelope>>,
    _immediate_disconnect_tx: Option<Sender<RequestEnvelope>>,
    /// Pending packets from last session
    pending: VecDeque<RequestEnvelope>,
    /// Requests admitted by the event loop and waiting for protocol scheduling.
    queued: OutboundScheduler<RequestEnvelope>,
    /// Topic Alias mappings at the most recent connection-cleanup drain boundary.
    ///
    /// Retained for the deprecated external reconnect-repair hook until repair or reconnect starts.
    /// Strict admission rejects late alias publishes, so it does not need this seed.
    #[allow(
        clippy::box_collection,
        reason = "keep legacy repair metadata off the idle event loop"
    )]
    reconnect_topic_aliases: Option<Box<std::collections::HashMap<u16, bytes::Bytes>>>,
    publish_admission: Option<std::sync::Arc<ManagedPublishAdmission>>,
    /// Network connection to the broker.
    ///
    /// This is installed only after every fallible establishment step has completed. Connected-only
    /// helpers are reached through [`Self::select`], which [`Self::poll`] calls only while this is
    /// `Some`.
    network: Option<Network>,
    next_poll_source: PollSource,
    /// Keep alive time
    keepalive_timeout: Option<Pin<Box<Sleep>>>,
    /// Absolute budget for draining ready packets after a keepalive expiry.
    keepalive_scan_deadline: Option<Instant>,
    /// Keep alive interval effective for the current network connection.
    effective_keep_alive: Duration,
    /// Identity of pending work and any installed local session.
    session: SessionOwnership,
    /// Session Expiry Interval governing the current or most recently closed connection.
    effective_session_expiry_interval: Option<u32>,
    /// Current connection resumed broker state without matching local packet-id ownership.
    broker_only_session_resume: bool,
    /// Persistent session store lifecycle flags.
    session_store: SessionStoreState,
    /// Committed session observation for the current accepted connection.
    connack_session: Option<ConnAckSessionDiagnostics>,
    pending_disconnect: Option<PendingDisconnect>,
    #[cfg(feature = "ordered-shutdown")]
    ordered_completion: Option<Arc<crate::disconnect::Completion>>,

    #[cfg(feature = "ordered-shutdown")]
    ordered_packet: Option<crate::Disconnect>,

    /// Terminal error deferred until committed application notifications are delivered.
    #[cfg(feature = "ordered-shutdown")]
    terminal_error: Option<Box<ConnectionError>>,

    #[cfg(feature = "ordered-shutdown")]
    publish_ledger: Arc<crate::disconnect::Ledger>,

    #[cfg(feature = "ordered-shutdown")]
    shutdown_phase: crate::ShutdownPhase,

    disconnect_complete: bool,
    active_redirect: Option<ActiveRedirect>,
    pending_redirect_origin_qos2: Option<Box<PendingRedirectOriginQos2>>,
    pending_server_redirect: Option<PendingServerRedirect>,
    /// Connection error retained until queued broker and authentication events are delivered.
    pending_connection_error: Option<Box<ConnectionError>>,
    pending_redirect_shutdown: bool,
    // Wake deferred policies without draining unrelated controls or freeing queue capacity.
    #[cfg(feature = "async-redirect")]
    pub(crate) redirect_shutdown: Arc<tokio::sync::Notify>,
    #[cfg(feature = "async-redirect")]
    redirect_disconnect_observer: Option<Box<dyn Fn() + Send + Sync>>,
    redirect_attempts: usize,
    redirect_selected_reference: Option<String>,
    redirect_visited: Vec<String>,
    last_redirect_diagnostics: Option<RedirectDiagnostics>,
    last_connect_failure_phase: Option<ConnectFailurePhase>,
    #[cfg(feature = "tracing")]
    telemetry: crate::instrumentation::ConnectionTelemetry,
    /// Start of the pending queue head's delay, retained across poll cancellations.
    pending_wait_started: Option<Instant>,
    /// Normal requests in the channel ahead of the control at the back of pending.
    deferred_control_requests: usize,
    pub(crate) ack_submissions: Arc<AckSubmissions>,
}

#[derive(Default)]
struct RetainedRequestSenders {
    requests: Option<Sender<RequestEnvelope>>,
    control: Option<Sender<RequestEnvelope>>,
    immediate_disconnect: Option<Sender<RequestEnvelope>>,
}

/// CONNACK accepts the broker session before local verification completes.
/// Until commit, dropping the attempt also closes its network connection.
struct ConnAckGuard<'a> {
    eventloop: &'a mut EventLoop,
    expire_on_failure: bool,
    armed: bool,
}

impl Drop for ConnAckGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let driver = &mut *self.eventloop;
        driver.state.fail_auth_exchange_due_to_connection_closed();
        if self.expire_on_failure {
            driver.reset_session_state_internal(SessionStoreResetAction::Expire);
        }
    }
}

/// Fail an interrupted authentication exchange and preserve its events for subsequent polls.
struct AuthenticationPollGuard<'a> {
    eventloop: &'a mut EventLoop,
    armed: bool,
}

impl Drop for AuthenticationPollGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if self.eventloop.network.take().is_some() {
                self.eventloop.connack_session = None;
                self.eventloop.pending_connection_error = Some(Box::new(
                    ConnectionError::MqttState(StateError::ConnectionAborted),
                ));
            }
            self.eventloop
                .state
                .fail_auth_exchange_due_to_connection_closed();
        }
    }
}

/// Keep a response deadline attached only while its batch future is alive.
struct ResponseWriteDeadlineGuard<'a> {
    eventloop: &'a mut EventLoop,
    previous_deadline: Option<Instant>,
}

impl<'a> ResponseWriteDeadlineGuard<'a> {
    const fn new(eventloop: &'a mut EventLoop, deadline: Instant) -> Self {
        let previous_deadline = eventloop
            .network
            .as_mut()
            .expect("connected network")
            .replace_write_deadline(Some(deadline));
        Self {
            eventloop,
            previous_deadline,
        }
    }
}

impl Drop for ResponseWriteDeadlineGuard<'_> {
    fn drop(&mut self) {
        if let Some(network) = &mut self.eventloop.network {
            _ = network.replace_write_deadline(self.previous_deadline);
        }
    }
}

/// Events which can be yielded by the event loop
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::large_enum_variant)]
pub enum Event {
    Incoming(Incoming),
    Outgoing(Outgoing),
    Auth(AuthEvent),
    /// An application policy accepted an MQTT 5 broker redirect.
    ///
    /// The target connection is attempted by the next [`EventLoop::poll`] call.
    Redirect(RedirectOutcome),
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        if let Some(admission) = &self.publish_admission {
            admission.close();
        }
        // Channel storage can outlive its receiver while clients retain senders. Retire owned
        // notices here so shutdown releases reservations even for work never polled.
        let publish_queued = self.requests_rx.len();
        let control_queued = self.control_requests_rx.len();
        self.requests_rx.drain().take(publish_queued).for_each(drop);
        self.control_requests_rx
            .drain()
            .take(control_queued)
            .for_each(drop);
    }
}

#[cfg(feature = "session-recovery")]
#[path = "eventloop_recovery.rs"]
mod session_recovery;

impl EventLoop {
    /// Takes the latest rejected CONNACK or broker DISCONNECT, including all
    /// properties, even when polling returned an error or accepted a redirect.
    ///
    /// This observation does not change recovery or completion behavior. At most
    /// one packet is retained; take it after each poll before starting another
    /// connection attempt. The backing slot is allocated only on failure and
    /// released when the next MQTT handshake begins. It may duplicate an Incoming event.
    /// Authentication data and server-supplied text must not be logged indiscriminately.
    pub const fn take_connection_failure_packet(&mut self) -> Option<Packet> {
        self.state.connection_failure_packet.take()
    }

    /// Takes diagnostics captured when a followed connection succeeds or before
    /// a failed redirect restores the origin, including the selected SRV candidate.
    pub const fn take_last_redirect_diagnostics(&mut self) -> Option<RedirectDiagnostics> {
        self.last_redirect_diagnostics.take()
    }

    /// Attach optional owned attempt/routing observations. Does not change options or polling.
    pub fn set_connection_observation(&mut self, observation: crate::ConnectionObservation) {
        self.connection_observation = Some(observation);
        self.observe_configuration_route();
    }

    /// Notify a managed driver of a redirecting DISCONNECT before persistence,
    /// queued event delivery or policy approval can suspend the native poll.
    /// The observer must return promptly and must not reenter the event loop.
    #[cfg(feature = "async-redirect")]
    #[doc(hidden)]
    pub fn set_redirect_disconnect_observer(
        &mut self,
        observer: impl Fn() + Send + Sync + 'static,
    ) {
        self.redirect_disconnect_observer = Some(Box::new(observer));
    }

    fn observe_configuration_route(&self) {
        let route = self.active_redirect.as_ref().map_or_else(
            || {
                if self.configuration_origin {
                    crate::ConnectionRoute::Origin
                } else {
                    crate::ConnectionRoute::PermanentTarget
                }
            },
            |active| {
                if active.outcome.reason == RedirectReason::UseAnotherServer {
                    crate::ConnectionRoute::TemporaryTarget
                } else {
                    crate::ConnectionRoute::PermanentTarget
                }
            },
        );
        if let Some(observation) = &self.connection_observation {
            observation.set_route(route);
        }
    }

    fn observe_redirect_transition(&self) {
        if let Some(observation) = &self.connection_observation {
            observation.set_route(crate::ConnectionRoute::RedirectTransition);
        }
    }

    fn has_local_session_state(&self) -> bool {
        self.session
            .installed()
            .is_some_and(|identity| identity.matches(&self.options))
    }

    fn reconcile_connack_session(
        &mut self,
        session_present: bool,
    ) -> Result<SessionReconciliation, ConnectionError> {
        let clean_start = self.options.clean_start();
        let missing_local_state = !self.has_local_session_state();
        let allow_broker_only_resume = self
            .options
            .protocol_compatibility()
            .broker_session_resume_policy()
            == crate::BrokerSessionResumePolicy::AllowBrokerOnly;
        if session_present && (clean_start || (missing_local_state && !allow_broker_only_resume)) {
            return Err(ConnectionError::SessionStateMismatch {
                clean_start,
                session_present,
            });
        }

        let broker_only = session_present && missing_local_state && allow_broker_only_resume;
        let reconciliation = SessionReconciliation {
            disposition: if session_present {
                SessionDisposition::Resumed
            } else {
                SessionDisposition::Fresh
            },
            diagnostic: broker_only.then_some(ConnAckDiagnostic::BrokerOnlySessionResume),
        };
        // A reuse profile permits resumption. Only a matching CONNACK keeps
        // the origin's session alive. Record the break before awaiting any
        // checkpoint cleanup, and never undo it on a later hop.
        if let Some(active) = &mut self.active_redirect {
            active.session_preserved &= reconciliation.resumed_local_session();
        }
        if reconciliation.is_fresh() {
            // Requests admitted during this CONNECT belong to the current identity.
            self.reset_session_state_internal(SessionStoreResetAction::Keep);
        } else if let SessionOwnership::Restored(identity) = &self.session {
            self.session = SessionOwnership::Installed(identity.clone());
        }
        self.broker_only_session_resume = broker_only;
        Ok(reconciliation)
    }

    /// New MQTT `EventLoop`
    ///
    /// When connection encounters critical errors (like auth failure), user has a choice to
    /// access and update `options`, `state` and `requests`.
    pub fn new(options: MqttOptions, cap: usize) -> Self {
        let (requests_tx, requests_rx) = bounded(cap);
        let (control_requests_tx, control_requests_rx) = bounded(cap);
        let (immediate_disconnect_tx, immediate_disconnect_rx) = unbounded();
        Self::with_channel(
            options,
            requests_rx,
            control_requests_rx,
            immediate_disconnect_rx,
            RetainedRequestSenders {
                requests: Some(requests_tx),
                control: Some(control_requests_tx),
                immediate_disconnect: Some(immediate_disconnect_tx),
            },
            None,
        )
    }

    /// Internal constructor used by client builders.
    ///
    /// Unlike `EventLoop::new`, this does not keep an internal sender handle, so dropping all
    /// `AsyncClient` handles can terminate polling with `ConnectionError::RequestsDone`.
    #[cfg(test)]
    pub(crate) fn new_for_async_client_with_capacity(
        options: MqttOptions,
        capacity: RequestChannelCapacity,
    ) -> (
        Self,
        Sender<RequestEnvelope>,
        Sender<RequestEnvelope>,
        Sender<RequestEnvelope>,
    ) {
        #[cfg(feature = "ordered-shutdown")]
        let cap = match capacity {
            RequestChannelCapacity::Bounded(cap) => Some(cap),
            RequestChannelCapacity::Unbounded => None,
        };

        #[cfg(feature = "ordered-shutdown")]
        let gate = Arc::default();

        #[cfg(not(feature = "ordered-shutdown"))]
        let (requests_tx, requests_rx) = match capacity {
            RequestChannelCapacity::Bounded(cap) => bounded(cap),
            RequestChannelCapacity::Unbounded => unbounded(),
        };

        #[cfg(feature = "ordered-shutdown")]
        let (requests_tx, requests_rx) =
            rumqttc_core::admission::channel(cap, Arc::clone(&gate), false);

        #[cfg(not(feature = "ordered-shutdown"))]
        let (control_requests_tx, control_requests_rx) = match capacity {
            RequestChannelCapacity::Bounded(cap) => bounded(cap),
            RequestChannelCapacity::Unbounded => unbounded(),
        };

        #[cfg(feature = "ordered-shutdown")]
        let (control_requests_tx, control_requests_rx) =
            rumqttc_core::admission::channel(cap, Arc::clone(&gate), false);

        #[cfg(not(feature = "ordered-shutdown"))]
        let (immediate_disconnect_tx, immediate_disconnect_rx) = unbounded();

        #[cfg(feature = "ordered-shutdown")]
        let (immediate_disconnect_tx, immediate_disconnect_rx) =
            rumqttc_core::admission::channel(None, gate, true);

        let eventloop = Self::with_channel(
            options,
            requests_rx,
            control_requests_rx,
            immediate_disconnect_rx,
            RetainedRequestSenders::default(),
            None,
        );
        (
            eventloop,
            requests_tx,
            control_requests_tx,
            immediate_disconnect_tx,
        )
    }

    pub(crate) fn new_for_async_client_with_capacity_and_admission(
        options: MqttOptions,
        capacity: RequestChannelCapacity,
        publish_admission: Option<std::sync::Arc<ManagedPublishAdmission>>,
    ) -> (
        Self,
        Sender<RequestEnvelope>,
        Sender<RequestEnvelope>,
        Sender<RequestEnvelope>,
    ) {
        #[cfg(feature = "ordered-shutdown")]
        let cap = match capacity {
            RequestChannelCapacity::Bounded(cap) => Some(cap),
            RequestChannelCapacity::Unbounded => None,
        };

        #[cfg(feature = "ordered-shutdown")]
        let gate = Arc::default();

        #[cfg(not(feature = "ordered-shutdown"))]
        let (requests_tx, requests_rx) = match capacity {
            RequestChannelCapacity::Bounded(cap) => bounded(cap),
            RequestChannelCapacity::Unbounded => unbounded(),
        };

        #[cfg(feature = "ordered-shutdown")]
        let (requests_tx, requests_rx) =
            rumqttc_core::admission::channel(cap, Arc::clone(&gate), false);

        #[cfg(not(feature = "ordered-shutdown"))]
        let (control_requests_tx, control_requests_rx) = match capacity {
            RequestChannelCapacity::Bounded(cap) => bounded(cap),
            RequestChannelCapacity::Unbounded => unbounded(),
        };

        #[cfg(feature = "ordered-shutdown")]
        let (control_requests_tx, control_requests_rx) =
            rumqttc_core::admission::channel(cap, Arc::clone(&gate), false);

        #[cfg(not(feature = "ordered-shutdown"))]
        let (immediate_disconnect_tx, immediate_disconnect_rx) = unbounded();

        #[cfg(feature = "ordered-shutdown")]
        let (immediate_disconnect_tx, immediate_disconnect_rx) =
            rumqttc_core::admission::channel(None, gate, true);

        let eventloop = Self::with_channel(
            options,
            requests_rx,
            control_requests_rx,
            immediate_disconnect_rx,
            RetainedRequestSenders::default(),
            publish_admission,
        );
        (
            eventloop,
            requests_tx,
            control_requests_tx,
            immediate_disconnect_tx,
        )
    }

    /// Internal bounded constructor retained for tests that already choose a capacity.
    #[cfg(test)]
    pub(crate) fn new_for_async_client(
        options: MqttOptions,
        cap: usize,
    ) -> (Self, Sender<RequestEnvelope>) {
        let (eventloop, request_tx, _control_request_tx, _immediate_disconnect_tx) =
            Self::new_for_async_client_with_capacity(options, RequestChannelCapacity::Bounded(cap));
        (eventloop, request_tx)
    }

    fn with_channel(
        options: MqttOptions,
        requests_rx: Receiver<RequestEnvelope>,
        control_requests_rx: Receiver<RequestEnvelope>,
        immediate_disconnect_rx: Receiver<RequestEnvelope>,
        retained_senders: RetainedRequestSenders,
        publish_admission: Option<std::sync::Arc<ManagedPublishAdmission>>,
    ) -> Self {
        let pending = VecDeque::new();
        let inflight_limit = options.outgoing_inflight_upper_limit.unwrap_or(u16::MAX);
        let ack_mode = options.ack_mode;
        let topic_alias_policy = options.topic_alias_policy();
        let client_topic_alias_max = options.topic_alias_max().unwrap_or(0);
        let client_receive_maximum = options.receive_maximum().unwrap_or(u16::MAX);
        let effective_keep_alive = options.keep_alive;
        let effective_session_expiry_interval = options.session_expiry_interval();

        let authenticator = options.authenticator();
        let authentication_method = options.authentication_method();
        let mut state = MqttState::new_internal(
            inflight_limit,
            ack_mode,
            topic_alias_policy,
            client_topic_alias_max,
            client_receive_maximum,
            authentication_method,
            authenticator,
        );
        let ack_submissions = Arc::new(AckSubmissions::default());
        state.ack_tracking.attach(&ack_submissions);
        state.set_async_authenticator(options.async_authenticator());

        Self {
            #[cfg(feature = "session-recovery")]
            recovery: rumqttc_core::session_recovery::SessionRecoveryGate::new(
                options.client_id(),
                options.session_store_scope().to_owned(),
            ),
            session: SessionOwnership::provisional(&options),
            options,
            connection_observation: None,
            configuration_origin: true,
            state,
            requests_rx,
            control_requests_rx,
            immediate_disconnect_rx,
            _requests_tx: retained_senders.requests,
            _control_requests_tx: retained_senders.control,
            _immediate_disconnect_tx: retained_senders.immediate_disconnect,
            pending,
            queued: OutboundScheduler::default(),
            reconnect_topic_aliases: None,
            publish_admission,
            network: None,
            next_poll_source: PollSource::default(),
            keepalive_timeout: None,
            keepalive_scan_deadline: None,
            effective_keep_alive,
            effective_session_expiry_interval,
            broker_only_session_resume: false,
            session_store: SessionStoreState::default(),
            connack_session: None,
            pending_disconnect: None,
            #[cfg(feature = "ordered-shutdown")]
            ordered_completion: None,

            #[cfg(feature = "ordered-shutdown")]
            ordered_packet: None,

            #[cfg(feature = "ordered-shutdown")]
            terminal_error: None,

            #[cfg(feature = "ordered-shutdown")]
            publish_ledger: Arc::default(),

            #[cfg(feature = "ordered-shutdown")]
            shutdown_phase: crate::ShutdownPhase::Open,

            disconnect_complete: false,
            active_redirect: None,
            pending_redirect_origin_qos2: None,
            pending_server_redirect: None,
            pending_connection_error: None,
            pending_redirect_shutdown: false,
            #[cfg(feature = "async-redirect")]
            redirect_shutdown: Arc::default(),
            #[cfg(feature = "async-redirect")]
            redirect_disconnect_observer: None,
            redirect_attempts: 0,
            redirect_selected_reference: None,
            redirect_visited: Vec::new(),
            last_redirect_diagnostics: None,
            last_connect_failure_phase: None,
            #[cfg(feature = "tracing")]
            telemetry: crate::instrumentation::ConnectionTelemetry::default(),
            pending_wait_started: None,
            deferred_control_requests: 0,
            ack_submissions,
        }
    }

    /// Last session might contain packets which aren't acked. MQTT says these packets should be
    /// republished in the next session. Move pending messages from state to eventloop, drops the
    /// underlying network connection and clears the keepalive timeout if any.
    ///
    /// > NOTE: Use only when EventLoop is blocked on network and unable to immediately handle disconnect.
    /// > Pending requests are managed internally by the event loop.
    /// > Use [`pending_len`](Self::pending_len) or [`pending_is_empty`](Self::pending_is_empty)
    /// > for observation-only checks.
    /// >
    /// > Cleaning an established temporary redirect restores its predecessor before returning.
    pub fn clean(&mut self) {
        let temporary_redirect = self.active_redirect.as_ref().is_some_and(|active| {
            active.established && active.outcome.reason == RedirectReason::UseAnotherServer
        });
        let isolated_temporary_redirect = temporary_redirect
            && self
                .active_redirect
                .as_ref()
                .is_some_and(|active| !active.session_preserved);
        let reason = if isolated_temporary_redirect {
            NoticeFailureReason::Redirected
        } else {
            NoticeFailureReason::SessionReset
        };
        self.clean_with_notice_reason(reason);
        if temporary_redirect && let Err(error) = self.restore_redirect_origin() {
            self.pending_connection_error = Some(Box::new(error.into()));
        }
    }

    /// Discards manual incoming-publish acknowledgements currently waiting for event-loop
    /// processing while preserving every other request.
    ///
    /// `PUBACK` and `PUBREC` acknowledge connection-scoped inbound state and must not cross a
    /// reconnect boundary. [`Self::clean`] removes acknowledgements that are already visible when
    /// connection loss is processed, but a concurrent producer can enqueue another before its
    /// owner observes that loss. Connection owners that maintain their own acknowledgement-token
    /// generation can call this while advancing that generation under the same producer gate.
    ///
    /// This is an instantaneous drain, not a producer lock: callers are responsible for
    /// synchronizing acknowledgement producers across the surrounding generation transition.
    pub fn discard_pending_manual_acknowledgements(&mut self) {
        self.ack_submissions.discard_submissions();
        self.finish_deferred_control_snapshot();
        if self
            .pending
            .front()
            .is_some_and(|envelope| !should_replay_after_reconnect(&envelope.request))
        {
            self.pending_wait_started = None;
        }
        self.pending
            .retain(|envelope| should_replay_after_reconnect(&envelope.request));

        let queued: Vec<_> = self.queued.drain().collect();
        for envelope in queued {
            if should_replay_after_reconnect(&envelope.request) {
                self.queued.push_back(envelope);
            }
        }

        for envelope in self.requests_rx.drain() {
            if should_replay_after_reconnect(&envelope.request) {
                self.pending.push_back(envelope);
            }
        }
        for envelope in self.control_requests_rx.drain() {
            if should_replay_after_reconnect(&envelope.request) {
                self.pending.push_back(envelope);
            }
        }
    }

    /// Repairs topic-alias publishes admitted concurrently with connection cleanup.
    ///
    /// [`Self::clean`] rewrites every publish visible while a failed network connection is being
    /// cleaned, because topic aliases cannot be carried into the next network connection. A
    /// concurrent producer can nevertheless enqueue another publish after that drain has
    /// completed. Connection owners that validate aliases outside the event loop can call this
    /// method under their producer gate. Repair starts with the mappings captured at the cleanup
    /// boundary and applies later rebindings in request order.
    ///
    /// Alias-bearing publishes with a recoverable topic are rewritten to use that concrete topic
    /// without an alias. A tracked alias-only publish whose topic cannot be recovered is removed
    /// and completed with [`PublishNoticeError::TopicAliasReplayUnavailable`]. All other requests
    /// retain their relative order.
    ///
    /// This is an instantaneous drain, not a producer lock: callers are responsible for
    /// synchronizing publish producers across the surrounding connection transition.
    /// Call after cleanup and before polling to reconnect; the saved mappings are released when
    /// the next connection attempt starts. Strict-admission clients repair publishes during cleanup and
    /// do not retain mappings for this hook.
    #[deprecated(
        since = "0.34.0-alpha",
        note = "builder-created clients now synchronize publish admission and reconnect repair internally"
    )]
    pub fn prepare_pending_topic_aliases_for_reconnect(&mut self) {
        self.finish_deferred_control_snapshot();
        self.pending_wait_started = None;
        let mut topic_aliases = self
            .reconnect_topic_aliases
            .take()
            .map(|aliases| *aliases)
            .unwrap_or_default();
        let pending = std::mem::take(&mut self.pending);
        for envelope in pending {
            self.push_replay_envelope(envelope, &mut topic_aliases);
        }

        let queued: Vec<_> = self.queued.drain().collect();
        for envelope in queued {
            self.push_replay_envelope(envelope, &mut topic_aliases);
        }

        let drained_requests: Vec<_> = self.requests_rx.drain().collect();
        for envelope in drained_requests {
            self.push_replay_envelope(envelope, &mut topic_aliases);
        }
        let drained_control_requests: Vec<_> = self.control_requests_rx.drain().collect();
        for envelope in drained_control_requests {
            self.push_replay_envelope(envelope, &mut topic_aliases);
        }
    }

    fn take_pending_for_alias_repair(&mut self) -> VecDeque<RequestEnvelope> {
        // The pending queue can contain publishes captured on this connection.
        // Run them through the same alias repair as requests from the channel.
        let repair_pending = self
            .pending
            .iter()
            .any(|envelope| envelope.replay_delay.needs_alias_repair());
        #[cfg(feature = "ordered-shutdown")]
        let repair_pending = repair_pending || self.requests_rx.gate().has_fence();
        if !repair_pending {
            return VecDeque::new();
        }
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|envelope| {
            !envelope.replay_delay.needs_alias_repair()
                || should_replay_after_reconnect(&envelope.request)
        });
        pending
    }

    fn attach_ack_tracking(&mut self) {
        if !self.state.ack_tracking.attach(&self.ack_submissions) {
            self.pending_redirect_origin_qos2 = None;
        }
    }

    fn clean_with_notice_reason(&mut self, reason: NoticeFailureReason) {
        self.clean_connection(reason);
        self.state.events.clear();
    }

    fn clean_connection(&mut self, reason: NoticeFailureReason) {
        self.attach_ack_tracking();
        self.ack_submissions.connection_lost();
        self.pending_wait_started = None;
        #[cfg(feature = "session-recovery")]
        self.recovery.disconnected(
            self.options.client_id(),
            self.options.session_store_scope().to_owned(),
        );
        let publish_admission = self.publish_admission.clone();
        let _admission_cleanup = publish_admission
            .as_ref()
            .map(|admission| admission.begin_connection_cleanup());
        self.finish_deferred_control_snapshot();
        #[cfg(feature = "tracing")]
        self.telemetry.finish_established_connection();
        self.network = None;
        self.connack_session = None;
        self.keepalive_timeout = None;
        self.keepalive_scan_deadline = None;
        self.pending_disconnect = None;
        let older_pending = self.take_pending_for_alias_repair();
        let pending_len = self.pending.len();
        let mut replay_topic_aliases = self.state.replay_topic_aliases();

        let (active, newer_pubrel) = self.state.clean_with_notices_for_reconnect();
        for clean in active {
            self.push_replay_envelope(
                RequestEnvelope::from_clean(clean),
                &mut replay_topic_aliases,
            );
        }

        let queued: Vec<_> = self.queued.drain().collect();
        for envelope in queued {
            if should_replay_after_reconnect(&envelope.request) {
                self.push_replay_envelope(envelope, &mut replay_topic_aliases);
            }
        }

        // Sent and scheduled packets precede the requests still waiting in pending.
        self.pending.rotate_left(pending_len);

        for envelope in older_pending {
            self.push_replay_envelope(envelope, &mut replay_topic_aliases);
        }
        #[cfg(feature = "ordered-shutdown")]
        let newer_pubrel = {
            let mut newer_pubrel = newer_pubrel;
            for clean in &mut newer_pubrel {
                clean.notice = self
                    .publish_ledger
                    .observe_publish(&clean.request, clean.notice.take());
            }
            newer_pubrel
        };
        self.insert_newer_pubrel(newer_pubrel.into_iter().map(RequestEnvelope::from_clean));

        // drain requests from channel which weren't yet received
        let drained_requests: Vec<_> = self.requests_rx.drain().collect();
        for envelope in drained_requests {
            // Wait for publish retransmission, else the broker could be confused by an unexpected
            // inbound acknowledgment replayed from a previous connection.
            if should_replay_after_reconnect(&envelope.request) {
                self.push_replay_envelope(envelope, &mut replay_topic_aliases);
            }
        }

        let drained_control_requests: Vec<_> = self.control_requests_rx.drain().collect();
        for envelope in drained_control_requests {
            // Wait for publish retransmission, else the broker could be confused by an unexpected
            // inbound acknowledgment replayed from a previous connection.
            if should_replay_after_reconnect(&envelope.request) {
                self.push_replay_envelope(envelope, &mut replay_topic_aliases);
            }
        }

        // Preserve the mapping exactly as it stood after the cleanup drain. A producer may
        // enqueue an alias-only publish and then a rebinding before the connection owner can take
        // its admission gate. The late repair must resolve the former against this boundary map,
        // then apply the latter in queue order.
        #[cfg(not(feature = "bounded-publish"))]
        let external_alias_repair = self.publish_admission.is_none();
        #[cfg(feature = "bounded-publish")]
        let external_alias_repair = self
            .publish_admission
            .as_ref()
            .is_none_or(|admission| !admission.requires_negotiated_capabilities());
        self.reconnect_topic_aliases = if external_alias_repair && !replay_topic_aliases.is_empty()
        {
            Some(Box::new(replay_topic_aliases))
        } else {
            None
        };
        #[cfg(feature = "ordered-shutdown")]
        self.restore_ordered_fence_after_cleanup();

        #[cfg(feature = "tracing")]
        crate::instrumentation::replay_prepared(
            self.telemetry.connection_generation(),
            &self.diagnostics(),
        );

        match reason {
            NoticeFailureReason::SessionReset => {
                self.state.fail_auth_exchange_due_to_session_reset();
            }
            NoticeFailureReason::Redirected => {
                self.state.fail_auth_exchange_due_to_redirect();
            }
        }
        self.state.reset_connection_scoped_state();
    }

    fn prioritize_replay_pubrel(&mut self) {
        let Some(first_qos2) = self.pending.iter().position(|envelope| {
            matches!(&envelope.request, Request::Publish(publish)
                if publish.qos == crate::mqttbytes::QoS::ExactlyOnce)
        }) else {
            return;
        };
        let is_replayed_pubrel = |envelope: &RequestEnvelope| {
            envelope.replay && matches!(&envelope.request, Request::PubRel(_))
        };
        if !self.pending.range(first_qos2..).any(is_replayed_pubrel) {
            return;
        }

        // Finish sending older PUBRELs before a PUBLISH can elicit a new PUBREC.
        // Keep the relative order of PUBLISHes and of replayed PUBRELs.
        let mut pending: Vec<_> = std::mem::take(&mut self.pending).into();
        let pubrels: Vec<_> = pending
            .extract_if(first_qos2.., |envelope| is_replayed_pubrel(envelope))
            .collect();
        pending.splice(first_qos2..first_qos2, pubrels);
        self.pending = pending.into();
    }

    fn insert_newer_pubrel(&mut self, requests: impl ExactSizeIterator<Item = RequestEnvelope>) {
        let count = requests.len();
        if count == 0 {
            return;
        }

        // Follow the older PUBRELs without moving past later control requests.
        let position = self
            .pending
            .iter()
            .rposition(|envelope| {
                envelope.replay && matches!(&envelope.request, Request::PubRel(_))
            })
            .map_or(0, |last| last + 1);
        self.pending.extend(requests);
        self.pending.make_contiguous()[position..].rotate_right(count);
    }

    fn push_replay_envelope(
        &mut self,
        mut envelope: RequestEnvelope,
        replay_topic_aliases: &mut std::collections::HashMap<u16, bytes::Bytes>,
    ) {
        if envelope.replay_delay.needs_alias_repair() {
            envelope.replay_delay = ReplayDelay::Apply;
        }
        // Cleanup can reject queued publishes before normal request handling observes them.
        // Attach their observation first so replay rejection also fails ordered shutdown.
        #[cfg(feature = "ordered-shutdown")]
        {
            envelope.notice = self
                .publish_ledger
                .observe_publish(&envelope.request, envelope.notice);
        }
        if let Err(err) = MqttState::prepare_request_for_replay_with_aliases(
            &mut envelope.request,
            replay_topic_aliases,
        ) {
            if envelope.replay {
                self.state.discard_replayed_request(&envelope.request);
            }
            if let Some(TrackedNoticeTx::Publish(notice)) = envelope.notice {
                notice.error(err);
            }
            return;
        }

        self.pending.push_back(envelope);
    }

    /// Number of pending requests queued for retransmission.
    pub fn pending_len(&self) -> usize {
        self.pending.len() + self.queued.len()
    }

    /// Returns true when there are no pending requests queued for retransmission.
    pub fn pending_is_empty(&self) -> bool {
        self.pending.is_empty() && self.queued.is_empty()
    }

    /// Returns an observation-only snapshot of event-loop runtime state.
    ///
    /// The snapshot is captured synchronously during this call and does not record state changes
    /// before or after it. Request-channel lengths may change while their fields are read because
    /// client handles can enqueue concurrently. Constructing the nested outbound snapshot scans
    /// protocol tracking vectors and bitsets whose sizes scale with active/configured protocol
    /// state. Incoming publish tracking bitsets span the MQTT packet-identifier range; the
    /// outbound packet-identifier reservation count itself is maintained incrementally.
    ///
    /// Code that owns and drives the event loop can inspect it between polls:
    ///
    /// ```no_run
    /// # use rumqttc::{AsyncClient, ConnectionError, MqttOptions};
    /// # async fn inspect_once() -> Result<(), ConnectionError> {
    /// let options = MqttOptions::new("diagnostics-example", "localhost");
    /// let (_client, mut eventloop) = AsyncClient::builder(options).build();
    ///
    /// let _event = eventloop.poll().await?;
    /// let snapshot = eventloop.diagnostics();
    /// println!("connected={}, inflight={}", snapshot.connected, snapshot.outbound.inflight);
    /// # Ok(())
    /// # }
    /// ```
    #[allow(clippy::too_many_lines)]
    #[must_use]
    pub fn diagnostics(&self) -> EventLoopDiagnostics {
        let pending_replay_len = self.pending.len();
        let queued_len = self.queued.len();
        EventLoopDiagnostics {
            #[cfg(feature = "ordered-shutdown")]
            shutdown_phase: if self.shutdown_phase != crate::ShutdownPhase::Open {
                self.shutdown_phase
            } else if self.requests_rx.gate().has_fence() {
                crate::ShutdownPhase::Approaching
            } else if self.pending_disconnect.is_some() {
                crate::ShutdownPhase::AdmittedDrain
            } else {
                crate::ShutdownPhase::Open
            },

            #[cfg(feature = "ordered-shutdown")]
            disconnect_fence_sequence: self.requests_rx.gate().snapshot().0,

            #[cfg(feature = "ordered-shutdown")]
            disconnect_deadline: self.requests_rx.gate().snapshot().1,

            #[cfg(feature = "ordered-shutdown")]
            ordered_local_queued_publishes: self.requests_rx.gate().snapshot().0.map(|fence| {
                self.pending
                    .iter()
                    .chain(self.queued.iter())
                    .filter(|envelope| {
                        envelope.meta.sequence <= fence
                            && matches!(envelope.request, Request::Publish(_))
                    })
                    .count()
            }),

            connected: self.network.is_some(),
            disconnecting: self.pending_disconnect.is_some()
                || self.pending_redirect_shutdown
                || !self.immediate_disconnect_rx.is_empty(),
            disconnect_complete: self.disconnect_complete,
            queues: QueueDiagnostics {
                pending_replay_len,
                queued_len,
                pending_len: pending_replay_len + queued_len,
                requests_rx_len: self.requests_rx.len(),
                control_requests_rx_len: self.control_requests_rx.len(),
                immediate_disconnect_rx_len: self.immediate_disconnect_rx.len(),
            },
            outbound: self.state.outbound_diagnostics(),
            session: SessionDiagnostics {
                connack: self.connack_session,
                session_store_configured: self.options.session_store.is_some(),
                session_store_loaded: self.session_store.loaded,
                session_store_clear_pending: self.session_store.clear_pending(&self.options),
                local_session_state_matches_client_id: self
                    .session
                    .installed()
                    .is_some_and(|identity| identity.key.client_id() == self.options.client_id),
                broker_only_session_resume: self.broker_only_session_resume,
            },
            config: RuntimeConfigDiagnostics {
                configured_read_batch_size: self.options.read_batch_size(),
                effective_read_batch_size: self.effective_read_batch_size(),
                max_request_batch: self.options.max_request_batch(),
            },
            redirect: RedirectDiagnostics {
                selected_reference: self.redirect_selected_reference.clone(),
                policy_configured: self.options.redirect_policy().is_some(),
                attempts: self.redirect_attempts,
                attempt_limit: self
                    .options
                    .redirect_policy()
                    .map(|policy| policy.max_attempts().get()),
                visited_endpoints: self.redirect_visited.len(),
                active: self.active_redirect.is_some(),
                target_established: self
                    .active_redirect
                    .as_ref()
                    .is_some_and(|active| active.established),
                reason: self
                    .active_redirect
                    .as_ref()
                    .map(|active| active.outcome.reason),
                srv_owner: self.active_redirect.as_ref().and_then(|active| {
                    active.srv.as_ref().map(|srv| match srv {
                        SrvRedirectState::Unresolved { owner, .. } => owner.clone(),
                        SrvRedirectState::Resolved(plan) => plan.owner.clone(),
                    })
                }),
                srv_candidate_index: self.active_redirect.as_ref().and_then(|active| match active
                    .srv
                    .as_ref()?
                {
                    SrvRedirectState::Unresolved { .. } => None,
                    SrvRedirectState::Resolved(plan) => plan.current_index,
                }),
                srv_candidate_count: self.active_redirect.as_ref().and_then(|active| match active
                    .srv
                    .as_ref()?
                {
                    SrvRedirectState::Unresolved { .. } => None,
                    SrvRedirectState::Resolved(plan) => Some(plan.candidate_count),
                }),
                srv_current_target: self.active_redirect.as_ref().and_then(|active| {
                    match active.srv.as_ref()? {
                        SrvRedirectState::Unresolved { .. } => None,
                        SrvRedirectState::Resolved(plan) => plan
                            .current
                            .as_ref()
                            .map(|target| format!("{}:{}", target.target, target.port)),
                    }
                }),
            },
        }
    }

    /// Returns true when all request sources are drained and no more work remains.
    fn all_request_sources_drained(&self) -> bool {
        self.queued.is_empty()
            && self.pending.is_empty()
            && self.pending_disconnect.is_none()
            && self.requests_rx.is_disconnected()
            && self.requests_rx.is_empty()
            && self.control_requests_rx.is_disconnected()
            && self.control_requests_rx.is_empty()
            && self.state.outbound_requests_drained()
    }

    /// Drains pending and scheduled requests and fails tracked notices with the given reason.
    /// Requests buffered in the client channels remain available for admission.
    ///
    /// Returns the number of pending requests removed from the queue.
    pub fn drain_pending_as_failed(&mut self, reason: NoticeFailureReason) -> usize {
        self.discard_pending_requests(|notice| Self::fail_tracked_notice(notice, reason))
    }

    fn discard_pending_requests(
        &mut self,
        mut discard_notice: impl FnMut(TrackedNoticeTx),
    ) -> usize {
        self.deferred_control_requests = 0;
        self.pending_wait_started = None;
        let mut drained = 0;
        for envelope in self.pending.drain(..).chain(self.queued.drain()) {
            if envelope.replay
                && let Request::PubRel(pubrel) = &envelope.request
            {
                self.state.discard_queued_pubrel_replay(pubrel.pkid);
            }
            if let Some(notice) = envelope.into_discard_notice(
                #[cfg(feature = "ordered-shutdown")]
                &self.publish_ledger,
            ) {
                discard_notice(notice);
            }
            drained += 1;
        }
        drained
    }

    fn fail_tracked_notice(notice: TrackedNoticeTx, reason: NoticeFailureReason) {
        match notice {
            TrackedNoticeTx::AckSubmission(_) => {}
            TrackedNoticeTx::Publish(notice) => {
                notice.error(reason.publish_error());
            }
            TrackedNoticeTx::Subscribe(notice) => {
                notice.error(reason.subscribe_error());
            }
            TrackedNoticeTx::Unsubscribe(notice) => {
                notice.error(reason.unsubscribe_error());
            }
            TrackedNoticeTx::Auth(notice) => {
                notice.error(reason.auth_error());
            }
        }
    }

    fn drain_request_channels_as_failed(&mut self, reason: NoticeFailureReason) {
        self.finish_deferred_control_snapshot();
        #[cfg(feature = "ordered-shutdown")]
        let mut lost_publish = false;
        for envelope in self
            .requests_rx
            .drain()
            .chain(self.control_requests_rx.drain())
        {
            #[cfg(feature = "ordered-shutdown")]
            {
                // The fence belongs to the client, even across a redirect rollback.
                if envelope.is_ordered_fence() {
                    self.pending.push_back(envelope);
                    continue;
                }
                lost_publish |= matches!(reason, NoticeFailureReason::SessionReset)
                    && matches!(envelope.request, Request::Publish(_) | Request::PubRel(_));
            }
            if let Some(notice) = envelope.into_discard_notice(
                #[cfg(feature = "ordered-shutdown")]
                &self.publish_ledger,
            ) {
                Self::fail_tracked_notice(notice, reason);
            }
        }
        #[cfg(feature = "ordered-shutdown")]
        if lost_publish {
            self.fail_ordered_on_session_reset();
        }
    }

    fn drop_unprocessed_requests(&mut self) {
        self.pending_redirect_origin_qos2 = None;
        self.reconnect_topic_aliases = None;
        #[cfg(feature = "ordered-shutdown")]
        self.requests_rx.gate().terminate();

        #[cfg(feature = "ordered-shutdown")]
        if self.requests_rx.gate().has_fence() {
            self.pending.extend(self.requests_rx.drain());
            self.pending.extend(self.control_requests_rx.drain());
            self.discard_pending_requests(|notice| {
                Self::discard_shutdown_notice(notice, false, false);
            });
        }

        // Dropping notice senders resolves tracked handles with the existing Recv error.
        self.discard_pending_requests(drop);
        self.requests_rx.drain().for_each(drop);
        self.control_requests_rx.drain().for_each(drop);
    }

    /// Clears eventloop and state tracking bound to a previous session.
    pub fn reset_session_state(&mut self) {
        if self.session.identity().matches(&self.options) {
            self.reset_session_state_internal(SessionStoreResetAction::Clear);
        } else {
            self.reset_session_and_channels(SessionStoreResetAction::Clear);
        }
    }

    fn reset_session_and_channels(&mut self, store_reset: SessionStoreResetAction) {
        // A later CONNACK can resume the replacement session, but can never
        // re-establish continuity with the redirect origin.
        if let Some(active) = &mut self.active_redirect {
            active.session_preserved = false;
        }
        // Serialize the channel snapshot with publish admission. Drop old
        // reservations before loading the new store, without holding a
        // producer lock across a store operation.
        let admission = self.publish_admission.clone();
        let _cleanup = admission.as_ref().map(|admission| {
            let live_aliases = self
                .network
                .as_ref()
                .map(|_| self.state.replay_topic_aliases());
            admission.begin_session_reset(live_aliases)
        });
        self.drain_request_channels_as_failed(NoticeFailureReason::SessionReset);
        self.reset_session_state_internal(store_reset);
    }

    fn reset_session_state_for_redirect(&mut self) {
        self.state.ack_tracking.attach(&self.ack_submissions);
        self.pending_redirect_origin_qos2 = None;
        self.reconnect_topic_aliases = None;
        self.connack_session = None;
        // Connection cleanup may have put the fence back in pending. Keep
        // its sender alive until poll resolves the actual shutdown outcome.
        #[cfg(feature = "ordered-shutdown")]
        let fence = self.take_pending_fence();
        self.drain_pending_as_failed(NoticeFailureReason::Redirected);
        self.drain_request_channels_as_failed(NoticeFailureReason::Redirected);
        #[cfg(feature = "ordered-shutdown")]
        self.pending.extend(fence);
        self.state.fail_reauth_exchange_due_to_redirect();
        self.state
            .reset_session_state_with_reason(NoticeFailureReason::Redirected, false);
        self.reset_session_ownership(NoticeFailureReason::Redirected);
    }

    #[cfg(feature = "ordered-shutdown")]
    fn fail_ordered_on_session_reset(&mut self) {
        if !self.disconnect_complete && self.requests_rx.gate().has_fence() {
            self.finish_ordered(Err(crate::DisconnectNoticeError::SessionReset));
            self.requests_rx.gate().terminate();
            self.disconnect_complete = true;
        }
    }

    fn reset_session_state_internal(&mut self, store_reset: SessionStoreResetAction) {
        #[cfg(feature = "ordered-shutdown")]
        if store_reset == SessionStoreResetAction::Clear {
            self.fail_ordered_on_session_reset();
        }
        self.state.ack_tracking.attach(&self.ack_submissions);
        self.pending_redirect_origin_qos2 = None;
        self.reconnect_topic_aliases = None;
        #[cfg(feature = "ordered-shutdown")]
        let fence = if store_reset == SessionStoreResetAction::Expire {
            // The handshake error (or deadline) must resolve this fence.
            self.take_pending_fence()
        } else {
            self.take_fence_on_session_reset()
        };

        self.drain_pending_as_failed(NoticeFailureReason::SessionReset);
        #[cfg(feature = "ordered-shutdown")]
        self.pending.extend(fence);
        self.state.fail_reauth_exchange_due_to_session_reset();
        self.state.reset_session_state_with_reason(
            NoticeFailureReason::SessionReset,
            self.network.is_some(),
        );
        if self.network.is_none() {
            self.connack_session = None;
        }
        self.reset_session_ownership(NoticeFailureReason::SessionReset);
        match store_reset {
            SessionStoreResetAction::Keep => {}
            SessionStoreResetAction::Clear => self.session_store.require_clear(&self.options),
            SessionStoreResetAction::Expire => self.session_store.defer_clear(&self.options),
        }
    }

    fn reset_session_ownership(&mut self, reason: NoticeFailureReason) {
        #[cfg(feature = "ordered-shutdown")]
        if self.session.has_provisional_replay() {
            self.publish_ledger.record_failure(reason.publish_error());
        }
        #[cfg(not(feature = "ordered-shutdown"))]
        let _ = reason;
        self.session = SessionOwnership::provisional(&self.options);
        self.broker_only_session_resume = false;
        self.session_store.loaded = false;
    }

    fn prepare_session_for_connect(&mut self) {
        let same_identity = self.session.identity().matches(&self.options);
        if same_identity && self.session.installed().is_some() {
            return;
        }

        // Resetting foreign state can release reservations and wake producers.
        // Close admission before releasing any of the old session's capacity.
        #[cfg(feature = "bounded-publish")]
        if self.options.session_store.is_some() && !self.options.clean_start() {
            self.begin_publish_recovery();
        }
        if !same_identity {
            self.reset_session_and_channels(SessionStoreResetAction::Keep);
        }
        // A cancelled attempt may have checked the store without installing it.
        self.session_store.loaded = false;
    }

    #[cfg(feature = "bounded-publish")]
    fn begin_publish_recovery(&self) {
        if let Some(admission) = &self.publish_admission {
            admission.begin_recovery();
        }
    }

    #[cfg(feature = "bounded-publish")]
    fn finish_publish_recovery(&self) {
        if let Some(budget) = self
            .publish_admission
            .as_ref()
            .and_then(|admission| admission.budget.as_ref())
        {
            budget.recovery_pending(false);
        }
    }

    fn prepare_publish_replay(
        &self,
        mut session: PersistedSession,
    ) -> Result<PreparedReplay, SessionRestoreError> {
        self.state
            .validate_persisted_replay(&self.options, &mut session)?;
        #[cfg(feature = "bounded-publish")]
        let budget = self
            .publish_admission
            .as_ref()
            .and_then(|admission| admission.budget.as_ref());
        #[cfg(feature = "bounded-publish")]
        let reservations = if let Some(budget) = budget {
            let costs = session
                .replay
                .iter()
                .filter_map(crate::publish_budget::replay_charge)
                .collect::<Result<Vec<_>, _>>()?;
            Some(budget.reserve_replay(&costs)?)
        } else {
            None
        };
        Ok(PreparedReplay {
            session,
            #[cfg(feature = "bounded-publish")]
            reservations,
        })
    }

    fn restore_publish_replay(&mut self, prepared: PreparedReplay) {
        let session = prepared.session;
        #[cfg(feature = "bounded-publish")]
        let mut reservations = prepared.reservations.map(Vec::into_iter);
        let replay = MqttState::materialize_persisted_replay(session.replay).map(|request| {
            let envelope = RequestEnvelope::plain_replay(request);
            #[cfg(feature = "bounded-publish")]
            let mut envelope = envelope;
            #[cfg(feature = "bounded-publish")]
            if let Some(reservations) = &mut reservations
                && matches!(envelope.request, Request::Publish(_) | Request::PubRel(_))
            {
                let reservation = reservations
                    .next()
                    .expect("one reservation per restored publish");
                let mut notice = PublishNoticeTx::internal();
                notice.reserve(Some(reservation));
                notice.mark_transmission_started();
                envelope.notice = Some(TrackedNoticeTx::Publish(notice));
            }
            envelope
        });
        let start = self.pending.len();
        self.pending.extend(replay);
        self.state.restore_persisted_state(
            &session.incoming_qos2,
            self.pending.range(start..).map(|entry| &entry.request),
        );
        // The checkpoint predates requests drained by clean() during CONNECT,
        // including an ordered shutdown fence. Preserve order within both groups.
        self.pending.rotate_left(start);
    }

    async fn load_persisted_session_if_needed(&mut self) -> Result<SessionLoad, ConnectionError> {
        if self.session_store.clear_pending(&self.options) {
            self.clear_persisted_session().await?;
            #[cfg(feature = "ordered-shutdown")]
            self.reconcile_provisional_replay(&[])?;
            #[cfg(feature = "bounded-publish")]
            self.finish_publish_recovery();
            return Ok(SessionLoad::Ready);
        }

        if self.session_store.loaded || self.options.clean_start() {
            self.session_store.loaded = true;
            #[cfg(feature = "bounded-publish")]
            self.finish_publish_recovery();
            return Ok(SessionLoad::Ready);
        }

        let Some(store) = self.options.session_store() else {
            self.session_store.loaded = true;
            #[cfg(feature = "bounded-publish")]
            self.finish_publish_recovery();
            return Ok(SessionLoad::Ready);
        };

        let key = self.options.session_store_key();
        // Every fresh load owns recovery admission, including loads caused by public
        // option changes or retried after cancellation/error. No lock crosses the await.
        #[cfg(feature = "bounded-publish")]
        self.begin_publish_recovery();
        let Some(session) = store
            .load(&key)
            .await
            .map_err(ConnectionError::SessionStore)?
        else {
            #[cfg(feature = "ordered-shutdown")]
            self.reconcile_provisional_replay(&[])?;
            self.session_store.loaded = true;
            #[cfg(feature = "bounded-publish")]
            self.finish_publish_recovery();
            return Ok(SessionLoad::Ready);
        };

        let original_replay_len = session.replay.len();
        let replay = match self.prepare_publish_replay(session) {
            Ok(replay) => replay,
            Err(error @ SessionRestoreError::UnreplayableQoS2Publish { .. }) => {
                return Ok(SessionLoad::Unreplayable(error));
            }
            Err(error) => return Err(error.into()),
        };
        let filtered = replay.session.replay.len() != original_replay_len;
        // Only deferred loads need publish fingerprints. A retry can return an unfiltered
        // checkpoint, so compare it before installation replaces the owner.
        #[cfg(feature = "ordered-shutdown")]
        if filtered || self.session.has_provisional_replay() {
            self.reconcile_provisional_replay(&replay.session.replay)?;
        }
        if filtered {
            return Ok(SessionLoad::Filtered { store, key, replay });
        }
        self.install_loaded_session(key, replay);
        Ok(SessionLoad::Ready)
    }

    fn install_loaded_session(&mut self, key: crate::SessionStoreKey, prepared: PreparedReplay) {
        #[cfg(feature = "tracing")]
        let replay_count = prepared.session.replay.len();
        self.restore_publish_replay(prepared);
        self.pending_redirect_origin_qos2 = None;
        self.session = SessionOwnership::Restored(SessionIdentity::with_key(&self.options, key));
        self.session_store.checkpoint_updated(&self.options);
        #[cfg(feature = "bounded-publish")]
        self.finish_publish_recovery();
        #[cfg(feature = "tracing")]
        crate::instrumentation::session_restored(
            self.telemetry.connection_generation(),
            replay_count,
        );
    }

    fn buffered_replay_requests(&self) -> impl Iterator<Item = &Request> {
        self.queued
            .iter()
            .chain(self.pending.iter())
            .filter(|envelope| envelope.replay)
            .map(|envelope| &envelope.request)
    }

    fn persisted_session_save_with_expiry(
        &self,
        session_expiry_interval: Option<u32>,
    ) -> SessionSave {
        // Broker-only resume cannot reconstruct packet ownership. Saving a
        // partial checkpoint would authorize a later strict resume.
        if self.options.clean_start() || self.broker_only_session_resume {
            return SessionSave(None);
        }

        let Some(store) = self.options.session_store() else {
            return SessionSave(None);
        };

        // A fresh temporary target cleared the shared checkpoint at CONNACK.
        // Don't repopulate it with work the origin must never replay. A
        // committed Server Moved target no longer has an active redirect.
        if let Some(active) = &self.active_redirect
            && !active.session_preserved
            && active.previous_options.client_id == self.options.client_id
            && active.previous_options.session_store_scope() == self.options.session_store_scope()
            && active
                .previous_options
                .session_store
                .as_ref()
                .is_some_and(|origin| Arc::ptr_eq(origin, &store))
        {
            return SessionSave(None);
        }

        let session = self.state.persisted_session(
            &self.options,
            session_expiry_interval,
            self.buffered_replay_requests(),
        );
        SessionSave(Some((store, self.options.session_store_key(), session)))
    }

    fn persisted_session_save(&self) -> SessionSave {
        self.persisted_session_save_with_expiry(self.effective_session_expiry_interval)
    }

    async fn save_persisted_session(&mut self) -> Result<(), ConnectionError> {
        if self.persisted_session_save().save().await? {
            self.session_store.checkpoint_updated(&self.options);
            // An explicit reset can leave an established connection provisional.
            // Its new checkpoint already describes the live queues and reservations.
            if let SessionOwnership::Provisional { identity, .. } = &self.session
                && identity.matches(&self.options)
            {
                self.session = SessionOwnership::Installed(identity.clone());
            }
        }

        Ok(())
    }

    async fn persist_session_or_fail_qos0_notices(
        &mut self,
        qos0_notices: &mut Vec<PublishNoticeTx>,
        flush_notice: Option<PublishNoticeTx>,
    ) -> Result<(), ConnectionError> {
        if let Err(err) = self.save_persisted_session().await {
            let error = PublishNoticeError::SessionPersistence(err.to_string());
            for notice in qos0_notices.drain(..) {
                notice.error(error.clone());
            }
            if let Some(notice) = flush_notice {
                notice.error(error);
            }
            return Err(err);
        }

        if let Some(notice) = flush_notice {
            qos0_notices.push(notice);
        }
        Ok(())
    }

    async fn clear_persisted_session(&mut self) -> Result<(), ConnectionError> {
        let Some(store) = self.options.session_store() else {
            self.session_store.loaded = true;
            return Ok(());
        };

        let key = self.options.session_store_key();
        store
            .clear(&key)
            .await
            .map_err(ConnectionError::SessionStore)?;
        self.session_store.checkpoint_updated(&self.options);
        Ok(())
    }

    async fn clear_persisted_session_or_block_reload(&mut self) -> Result<(), ConnectionError> {
        self.session_store.require_clear(&self.options);
        self.clear_persisted_session().await
    }

    fn disconnect_session_expiry_interval(&self, disconnect: &Disconnect) -> Option<u32> {
        Self::disconnect_session_expiry_override(disconnect)
            .or(self.effective_session_expiry_interval)
    }

    fn disconnect_session_expiry_override(disconnect: &Disconnect) -> Option<u32> {
        disconnect
            .properties
            .as_ref()
            .and_then(|properties| properties.session_expiry_interval)
    }

    async fn checkpoint_after_connection_loss(&mut self) -> Result<(), ConnectionError> {
        if self.effective_session_expiry_interval.unwrap_or(0) == 0 {
            self.clear_persisted_session().await
        } else {
            self.save_persisted_session().await
        }
    }

    fn apply_connack_session_expiry_interval(&mut self, connack: &ConnAck) {
        self.effective_session_expiry_interval = connack
            .properties
            .as_ref()
            .and_then(|properties| properties.session_expiry_interval)
            .or_else(|| self.options.session_expiry_interval());
    }

    async fn complete_read_batch(
        &mut self,
        batch: ReadBatch,
    ) -> Result<ReadBatchOutcome, ConnectionError> {
        if batch.authentication.is_none() {
            return self.complete_read_batch_inner(batch).await;
        }
        let mut guard = AuthenticationPollGuard {
            eventloop: self,
            armed: true,
        };
        let result = guard.eventloop.complete_read_batch_inner(batch).await;
        guard.armed = false;
        result
    }

    async fn complete_read_batch_inner(
        &mut self,
        batch: ReadBatch,
    ) -> Result<ReadBatchOutcome, ConnectionError> {
        let ReadBatch {
            mut outcome,
            notices,
            authentication,
        } = batch;
        if let Err(err) = self.save_persisted_session().await {
            let error = err.to_string();
            for notice in notices {
                notice.persistence_error(error.clone());
            }
            return Err(err);
        }

        let flush_result = self
            .network
            .as_mut()
            .expect("connected event loop must have an active network")
            .flush()
            .await;
        for notice in notices {
            notice.complete();
        }
        flush_result?;
        if let Some(auth) = authentication {
            let response = self
                .state
                .handle_incoming_packet_with_effects_async(Incoming::Auth(auth))
                .await;
            let outgoing = match response {
                Ok(effects) => effects.complete_notices(),
                Err(error) => {
                    if matches!(
                        error,
                        StateError::Deserialization(super::mqttbytes::Error::ProtocolError)
                            | StateError::ProtocolViolation(_)
                    ) {
                        self.network
                            .as_mut()
                            .expect("connected network")
                            .send_protocol_error_disconnect()
                            .await;
                    }
                    return Err(error.into());
                }
            };
            if let Some(outgoing) = outgoing {
                let network = self.network.as_mut().expect("connected network");
                network.write(outgoing).await?;
                network.flush().await?;
                outcome = ReadBatchOutcome::ResponseWritten;
            }
        }
        Ok(outcome)
    }

    async fn complete_failed_read_batch(&mut self, error: ReadBatchError) -> ConnectionError {
        let ReadBatchError { source, notices } = error;
        #[cfg(feature = "async-redirect")]
        if matches!(source, StateError::ServerRedirect(_))
            && let Some(observer) = &self.redirect_disconnect_observer
        {
            observer();
        }
        if notices.is_empty() {
            return ConnectionError::MqttState(source);
        }

        if let Err(err) = self.save_persisted_session().await {
            let error = err.to_string();
            for notice in notices {
                notice.persistence_error(error.clone());
            }
            if let StateError::ServerRedirect(outcome) = source {
                self.pending_server_redirect = Some(PendingServerRedirect::DrainEvents(outcome));
            }
            return err;
        }

        for notice in notices {
            notice.complete();
        }
        ConnectionError::MqttState(source)
    }

    fn clean_after_deferred_redirect_failure(&mut self) -> bool {
        let outcome = match self.pending_server_redirect.take() {
            Some(PendingServerRedirect::DrainEvents(outcome)) => outcome,
            pending => {
                self.pending_server_redirect = pending;
                return false;
            }
        };

        self.observe_redirect_transition();
        self.pending_redirect_shutdown |= self.redirect_shutdown_requested();
        // Preserve the batch that preceded the redirect, excluding any
        // terminal authentication events appended during cleanup.
        let queued_events = self.state.events.len();
        self.clean_connection(NoticeFailureReason::Redirected);
        self.state.events.truncate(queued_events);
        self.pending_server_redirect = Some(PendingServerRedirect::Checkpoint(outcome));
        true
    }

    fn graceful_disconnect_requested(&mut self) -> bool {
        if self.pending_disconnect.is_some()
            || self
                .pending
                .iter()
                .any(|envelope| is_graceful_disconnect_request(&envelope.request))
            || self
                .queued
                .iter()
                .any(|envelope| is_graceful_disconnect_request(&envelope.request))
        {
            return true;
        }

        let mut requested = false;
        for mut envelope in self.control_requests_rx.drain() {
            requested |= is_graceful_disconnect_request(&envelope.request);
            match envelope.request {
                // Manual ACKs keep the existing control path.
                Request::PubAck(_) | Request::PubRec(_) => self.queued.push_back(envelope),
                Request::Subscribe(_) | Request::Unsubscribe(_) | Request::Auth(_)
                    if !envelope.replay =>
                {
                    envelope.replay_delay = ReplayDelay::RedirectControl;
                    #[cfg(feature = "ordered-shutdown")]
                    {
                        envelope.meta.staged_redirect_control = true;
                    }
                    self.pending.push_back(envelope);
                }
                _ => self.pending.push_back(envelope),
            }
        }
        requested
    }

    fn drain_immediate_disconnects(&self) -> bool {
        let mut requested = false;
        for envelope in self.immediate_disconnect_rx.drain() {
            debug_assert!(matches!(envelope.request, Request::DisconnectNow(_)));
            requested = true;
        }
        requested
    }

    fn redirect_shutdown_requested(&mut self) -> bool {
        self.finish_deferred_control_snapshot();
        // Ordered cleanup must still be able to identify an immediate override.
        self.graceful_disconnect_requested() || !self.immediate_disconnect_rx.is_empty()
    }

    fn finish_redirect_controls(&mut self, session_resumed: bool) {
        for envelope in &mut self.pending {
            if envelope.replay_delay == ReplayDelay::RedirectControl {
                // Only fresh subscription changes get an exemption on the resumed connection.
                envelope.replay_delay = if session_resumed
                    && matches!(
                        envelope.request,
                        Request::Subscribe(_) | Request::Unsubscribe(_)
                    ) {
                    ReplayDelay::Skip
                } else {
                    ReplayDelay::Apply
                };
            }
        }
    }

    fn finish_redirected_shutdown(&mut self) -> ConnectionError {
        #[cfg(feature = "ordered-shutdown")]
        {
            // Close the admission race before draining the priority lane.
            self.requests_rx.gate().terminate();
            if self.requests_rx.gate().has_fence() {
                return crate::DisconnectNoticeError::Redirected.into();
            }
        }
        self.drain_immediate_disconnects();
        self.pending_redirect_shutdown = false;
        self.pending_disconnect = None;
        // This path also handles a queued handshake redirect outside establish_connection.
        // Release an unestablished target before discarding the restored origin's work.
        if self
            .active_redirect
            .as_ref()
            .is_some_and(|active| !active.established)
        {
            if let Err(error) = self.rollback_redirect() {
                log::warn!("failed to restore the redirect origin during shutdown: {error}");
            }
        } else {
            self.observe_configuration_route();
        }
        self.drop_unprocessed_requests();
        self.disconnect_complete = true;
        ConnectionError::RequestsDone
    }

    fn current_redirect_endpoint_key(&self) -> Option<String> {
        let transport = self.options.transport();
        normalized_broker_key(self.options.broker(), &transport)
    }

    fn matches_parked_origin(&self, origin: &PendingRedirectOriginQos2) -> bool {
        // A policy-approved chain can transfer the origin session to a different
        // endpoint. A caller changing public options alone cannot do so.
        origin.matches(&self.options)
            || self.active_redirect.as_ref().is_some_and(|active| {
                active.session_preserved
                    && origin.matches(&active.previous_options)
                    && self
                        .current_redirect_endpoint_key()
                        .is_some_and(|endpoint| self.redirect_visited.last() == Some(&endpoint))
            })
    }

    fn redirect_origin_session(&self) -> Option<RedirectOriginSession> {
        let identity = self.session.installed()?;
        // Only a chain of session-reusing hops still owns the origin's live
        // state. After isolation, keep the original snapshot even if empty.
        if self
            .active_redirect
            .as_ref()
            .is_some_and(|active| !active.session_preserved)
            || self.options.clean_start()
            || self.effective_session_expiry_interval.unwrap_or(0) == 0
            || !identity.matches(&self.options)
        {
            return None;
        }

        Some(RedirectOriginSession {
            identity: identity.clone(),
            checkpoint: self.state.persisted_session(
                &self.options,
                self.effective_session_expiry_interval,
                self.buffered_replay_requests(),
            ),
            effective_session_expiry_interval: self.effective_session_expiry_interval,
            broker_only_session_resume: self.broker_only_session_resume,
            pending_qos2: self
                .pending_redirect_origin_qos2
                .as_ref()
                .filter(|origin| self.matches_parked_origin(origin))
                .map(|origin| origin.deliveries.clone())
                .or_else(|| {
                    self.state.ack_tracking.pending_qos2(|pkid| {
                        let pkid = usize::from(pkid);
                        self.state.incoming_pub.contains(pkid)
                            && !self.state.incoming_pubrec.contains(pkid)
                    })
                }),
        })
    }

    fn restore_redirect_origin(&mut self) -> Result<(), crate::SessionRestoreError> {
        let Some(active) = self.active_redirect.take() else {
            return Ok(());
        };
        let admission = self.publish_admission.clone();
        #[cfg(feature = "bounded-publish")]
        if let Some(budget) = admission
            .as_ref()
            .and_then(|admission| admission.budget.as_ref())
        {
            budget.recovery_pending(true);
        }
        let _cleanup = admission
            .as_ref()
            .map(|admission| admission.begin_connection_cleanup());
        self.options = active.previous_options;
        self.configuration_origin = active.previous_origin;
        self.observe_configuration_route();
        self.state.set_authenticator(self.options.authenticator());
        self.state
            .set_async_authenticator(self.options.async_authenticator());
        if !active.session_preserved || !self.session.identity().matches(&self.options) {
            self.reset_session_state_for_redirect();
            #[cfg(feature = "ordered-shutdown")]
            self.restore_provisional_publishes(active.parked_publishes);
        }
        if let Some(origin) = active
            .origin_session
            .filter(|origin| origin.identity.matches(&self.options))
        {
            let replay = self.prepare_publish_replay(origin.checkpoint)?;
            #[cfg(feature = "ordered-shutdown")]
            if self.session.has_provisional_replay() {
                self.update_provisional_publishes(&replay.session.replay);
            }
            self.restore_publish_replay(replay);
            self.session = SessionOwnership::Installed(origin.identity);
            self.effective_session_expiry_interval = origin.effective_session_expiry_interval;
            self.broker_only_session_resume = origin.broker_only_session_resume;
            self.session_store.loaded = true;
            self.pending_redirect_origin_qos2 = origin.pending_qos2.map(|deliveries| {
                Box::new(PendingRedirectOriginQos2 {
                    broker: self.options.broker().clone(),
                    transport: self.options.transport().redirect_identity(),
                    deliveries,
                })
            });
        }
        // A redirect during CONNECT can leave the origin checkpoint uninstalled.
        // Its next load must reserve replay capacity before producers can publish.
        #[cfg(feature = "bounded-publish")]
        if self.session_store.loaded
            || self.options.clean_start()
            || self.options.session_store().is_none()
        {
            self.finish_publish_recovery();
        }
        self.redirect_attempts = 0;
        self.redirect_selected_reference = None;
        self.redirect_visited.clear();
        // Cleanup recorded the target identity before the origin profile was restored.
        // Refresh disconnected admission; the gate retains an already admitted recovery's pin.
        #[cfg(feature = "session-recovery")]
        self.recovery.disconnected(
            self.options.client_id(),
            self.options.session_store_scope().to_owned(),
        );
        Ok(())
    }

    fn restore_resumed_origin_qos2(&mut self) {
        if let Some(origin) = self.pending_redirect_origin_qos2.take()
            && !self.broker_only_session_resume
            && self.matches_parked_origin(&origin)
        {
            let state = &mut self.state;
            state
                .ack_tracking
                .restore_pending_qos2(origin.deliveries, |pkid| {
                    let pkid = usize::from(pkid);
                    if state.incoming_puback.contains(pkid) || state.incoming_pub.contains(pkid) {
                        return false;
                    }
                    state.incoming_pub.insert(pkid);
                    true
                });
        }
    }

    fn apply_redirect_profile(&mut self, profile: &RedirectTargetProfile) -> bool {
        let old_authenticator = self.options.authenticator();
        let old_async_authenticator = self.options.async_authenticator();
        let admission = self.publish_admission.clone();
        // Serialize the gate and session transition with producer admission. Resetting the
        // old session can release reservations and wake producers before the target loads.
        let _cleanup = admission
            .as_ref()
            .map(|admission| admission.begin_connection_cleanup());
        if let Some(broker) = profile.broker() {
            self.options.broker = broker.clone();
        }
        self.options.transport = profile.transport();

        if let Some(authentication) = profile.authentication_policy() {
            self.options.set_auth(authentication.clone());
            if profile.reuses_authenticator() {
                self.options.authenticator = old_authenticator;
                self.options.async_authenticator = old_async_authenticator;
            } else {
                self.options.authenticator = None;
                self.options.async_authenticator = None;
                self.options.set_authentication_method(None);
                self.options.set_authentication_data(None);
            }
        } else {
            self.options.clear_auth();
            self.options.authenticator = None;
            self.options.async_authenticator = None;
            self.options.set_authentication_method(None);
            self.options.set_authentication_data(None);
        }
        if !profile.reuses_network_credentials() {
            #[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
            {
                self.options.proxy = None;
            }
            #[cfg(feature = "websocket")]
            {
                self.options.request_modifier = None;
                self.options.fallible_request_modifier = None;
            }
        }

        match profile.client_id_policy() {
            RedirectClientId::Fresh => {
                self.options.set_client_id(String::new());
            }
            RedirectClientId::Reuse => {}
            RedirectClientId::Replace(client_id) => {
                self.options.set_client_id(client_id.clone());
            }
        }

        match profile.session_policy() {
            RedirectSession::Isolated => {
                self.options.set_clean_start(true);
                self.options.set_session_expiry_interval(Some(0));
                self.options.clear_session_store();
                self.options.clear_session_store_scope();
            }
            RedirectSession::Reuse { store_scope } => {
                self.options.set_session_store_scope(store_scope.clone());
                if let Some(store) = &profile.session_store {
                    self.options.set_session_store_arc(Arc::clone(store));
                }
            }
        }

        let preserve_session = matches!(profile.client_id_policy(), RedirectClientId::Reuse)
            && matches!(profile.session_policy(), RedirectSession::Reuse { .. })
            && self.session.identity().matches(&self.options);
        #[cfg(feature = "bounded-publish")]
        if !preserve_session
            && self.options.session_store.is_some()
            && !self.options.clean_start()
            && let Some(budget) = admission
                .as_ref()
                .and_then(|admission| admission.budget.as_ref())
        {
            budget.recovery_pending(true);
        }

        if !preserve_session {
            #[cfg(feature = "ordered-shutdown")]
            self.park_origin_publish_replay();
            self.reset_session_state_for_redirect();
        }
        self.state.set_authenticator(self.options.authenticator());
        self.state
            .set_async_authenticator(self.options.async_authenticator());
        // Recovery admitted after profile acceptance belongs to the target identity.
        // A recovery already admitted during the transition keeps its original pin.
        #[cfg(feature = "session-recovery")]
        self.recovery.disconnected(
            self.options.client_id(),
            self.options.session_store_scope().to_owned(),
        );
        preserve_session
    }

    fn rollback_redirect(&mut self) -> Result<(), SessionRestoreError> {
        self.ack_submissions.connection_lost();
        self.last_redirect_diagnostics = Some(self.diagnostics().redirect);
        self.finish_redirect_controls(false);
        self.restore_redirect_origin()?;
        self.observe_configuration_route();
        Ok(())
    }

    fn redirect_failure(
        &mut self,
        outcome: RedirectOutcome,
        failure: RedirectFailure,
    ) -> ConnectionError {
        if let Err(error) = self.rollback_redirect() {
            return error.into();
        }
        RedirectError { outcome, failure }.into()
    }

    fn prepare_redirect_target(
        &mut self,
        outcome: &RedirectOutcome,
        references: &[crate::RedirectReference],
        profile: &RedirectTargetProfile,
    ) -> Result<Option<String>, ConnectionError> {
        if !references.contains(profile.reference()) {
            return Err(self.redirect_failure(outcome.clone(), RedirectFailure::UnadvertisedTarget));
        }

        self.redirect_selected_reference = Some(profile.reference().raw().to_owned());
        if self.redirect_visited.is_empty()
            && let Some(endpoint) = self.current_redirect_endpoint_key()
        {
            self.redirect_visited.push(endpoint);
        }
        let target_transport = profile.transport();
        let endpoint = profile.reference().endpoint_key(&target_transport);
        if endpoint
            .as_ref()
            .is_some_and(|endpoint| self.redirect_visited.contains(endpoint))
        {
            return Err(self.redirect_failure(outcome.clone(), RedirectFailure::Loop));
        }

        if let Err(error) = profile.validate(&self.options) {
            return Err(self.redirect_failure(outcome.clone(), RedirectFailure::Target(error)));
        }
        Ok(endpoint)
    }

    // Existing synchronous policy tests also assert that this path never yields.
    #[cfg(all(test, feature = "async-redirect"))]
    fn handle_redirect_outcome(
        &mut self,
        outcome: RedirectOutcome,
    ) -> Result<Event, ConnectionError> {
        self.decide_redirect(outcome)
            .now_or_never()
            .expect("synchronous redirect")
    }

    #[cfg(feature = "async-redirect")]
    async fn wait_for_redirect(
        &mut self,
        deadline: std::time::Instant,
        mut future: crate::redirect::RedirectFuture,
    ) -> crate::RedirectPolicyResult {
        use crate::RedirectPolicyFailure as Failure;
        // The public deadline and the C ABI use the monotonic system clock. Tokio
        // can have a different epoch when its clock is paused or advanced.
        let timeout = time::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
        tokio::pin!(timeout);
        #[cfg(feature = "session-recovery")]
        let recovery = Self::redirect_recovery_requested(Arc::clone(&self.recovery));
        #[cfg(not(feature = "session-recovery"))]
        let recovery = std::future::pending::<()>();
        tokio::pin!(recovery);
        loop {
            if std::time::Instant::now() >= deadline {
                return Err(Failure::Timeout.into());
            }
            select! {
                biased;
                () = &mut timeout => return Err(Failure::Timeout.into()),
                // Wake without consuming the immediate request. The ordered fence
                // must see it when resolving the notice and tracked operations.
                () = self.redirect_shutdown.notified() => {
                    #[cfg(feature = "ordered-shutdown")]
                    if self.requests_rx.gate().has_fence() {
                        return Err(Failure::Callback.into());
                    }
                    if self.redirect_shutdown_requested() {
                        self.pending_redirect_shutdown = true;
                        return Err(Failure::Callback.into());
                    }
                }
                () = &mut recovery => return Err(Failure::Callback.into()),
                result = &mut future => {
                    if std::time::Instant::now() >= deadline || Instant::now() >= timeout.deadline() {
                        return Err(Failure::Timeout.into());
                    }
                    let mut decision = result?;
                    if let RedirectDecision::Follow(profile) = &mut decision {
                        profile.limit_deadline(deadline);
                    }
                    return Ok(decision);
                }
            }
        }
    }

    #[cfg(all(feature = "session-recovery", feature = "async-redirect"))]
    async fn redirect_recovery_requested(
        gate: Arc<rumqttc_core::session_recovery::SessionRecoveryGate>,
    ) {
        // Register before checking the gate so admission cannot race the wait.
        let changed = gate.changed();
        tokio::pin!(changed);
        poll_fn(|cx| {
            if changed.as_mut().poll(cx).is_ready() || gate.requested() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    fn begin_redirect(
        &mut self,
        outcome: RedirectOutcome,
    ) -> Result<
        (
            RedirectOutcome,
            Vec<crate::RedirectReference>,
            crate::redirect::PolicyWork,
        ),
        ConnectionError,
    > {
        self.observe_redirect_transition();
        self.last_redirect_diagnostics = None;
        self.redirect_selected_reference = None;
        #[cfg(feature = "ordered-shutdown")]
        if self.requests_rx.gate().has_fence() {
            return Err(crate::DisconnectNoticeError::Redirected.into());
        }

        if self.pending_redirect_shutdown || self.redirect_shutdown_requested() {
            return Err(self.finish_redirected_shutdown());
        }

        let Some(policy) = self.options.redirect_policy() else {
            return Err(self.redirect_failure(outcome, RedirectFailure::Disabled));
        };

        if self.redirect_attempts >= policy.max_attempts().get() {
            return Err(self.redirect_failure(outcome, RedirectFailure::AttemptLimit));
        }

        let references = match parse_server_references(outcome.server_reference.as_deref()) {
            Ok(references) => references,
            Err(error) => {
                return Err(
                    self.redirect_failure(outcome, RedirectFailure::InvalidReference(error))
                );
            }
        };
        let context = RedirectContext {
            outcome: &outcome,
            references: &references,
            attempt: self.redirect_attempts + 1,
            client_id: &self.options.client_id,
            store_scope: self.options.session_store_scope(),
            has_session_store: self.options.session_store().is_some(),
            clean_start: self.options.clean_start(),
            session_expiry_interval: self.options.session_expiry_interval(),
        };
        let work = policy.decide(&context);
        Ok((outcome, references, work))
    }

    #[cfg(not(feature = "async-redirect"))]
    fn handle_redirect_outcome(
        &mut self,
        outcome: RedirectOutcome,
    ) -> Result<Event, ConnectionError> {
        let (outcome, references, crate::redirect::PolicyWork::Ready(decision)) =
            self.begin_redirect(outcome)?;
        self.finish_redirect_decision(outcome, &references, decision)
    }

    #[cfg(feature = "async-redirect")]
    async fn decide_redirect(
        &mut self,
        outcome: RedirectOutcome,
    ) -> Result<Event, ConnectionError> {
        let (outcome, references, work) = self.begin_redirect(outcome)?;
        let decision = match work {
            crate::redirect::PolicyWork::Ready(result) => result,
            crate::redirect::PolicyWork::Pending { deadline, future } => {
                self.pending_server_redirect =
                    Some(PendingServerRedirect::Interrupted(outcome.clone()));
                let result = self.wait_for_redirect(deadline, future).await;
                self.pending_server_redirect = None;
                result
            }
        };
        self.finish_redirect_decision(outcome, &references, decision)
    }

    #[cfg(all(
        feature = "async-redirect",
        any(feature = "ordered-shutdown", feature = "session-recovery")
    ))]
    const fn redirect_approval_interrupted(&self) -> bool {
        matches!(
            self.pending_server_redirect,
            Some(PendingServerRedirect::Interrupted(_))
        )
    }

    // Admission can outlive the poll waiting for approval. Resolve it before
    // applying a decision or rolling back a cancelled callback.
    fn check_redirect_completion(&mut self) -> Result<(), ConnectionError> {
        #[cfg(all(feature = "async-redirect", feature = "session-recovery"))]
        if self.recovery.requested() {
            // Recovery has pinned the current identity, including a temporary target.
            self.observe_configuration_route();
            return Err(ConnectionError::SessionRecoveryPending);
        }
        #[cfg(feature = "ordered-shutdown")]
        if self.requests_rx.gate().has_fence() {
            return Err(crate::DisconnectNoticeError::Redirected.into());
        }
        if self.pending_redirect_shutdown || self.redirect_shutdown_requested() {
            return Err(self.finish_redirected_shutdown());
        }
        Ok(())
    }

    fn finish_redirect_decision(
        &mut self,
        outcome: RedirectOutcome,
        references: &[crate::RedirectReference],
        decision: crate::RedirectPolicyResult,
    ) -> Result<Event, ConnectionError> {
        self.check_redirect_completion()?;
        let decision = match decision {
            Ok(decision) => decision,
            Err(error) => {
                return Err(self.redirect_failure(outcome, RedirectFailure::Target(error)));
            }
        };
        let RedirectDecision::Follow(profile) = decision else {
            return Err(self.redirect_failure(outcome, RedirectFailure::Rejected));
        };
        let endpoint = self.prepare_redirect_target(&outcome, references, &profile)?;
        let current_origin_session = self.redirect_origin_session();
        // Snapshotting pending session state is part of the decision budget.
        if let Err(error) = profile.validate(&self.options) {
            return Err(self.redirect_failure(outcome, RedirectFailure::Target(error)));
        }
        self.redirect_attempts += 1;
        if let Some(endpoint) = endpoint {
            self.redirect_visited.push(endpoint);
        }
        self.begin_redirect_hop(&outcome, &profile, current_origin_session);
        self.configuration_origin = false;
        self.observe_configuration_route();
        Ok(Event::Redirect(outcome))
    }

    fn begin_redirect_hop(
        &mut self,
        outcome: &RedirectOutcome,
        profile: &RedirectTargetProfile,
        origin_session: Option<RedirectOriginSession>,
    ) {
        let srv = profile
            .srv_owner()
            .map(|owner| SrvRedirectState::Unresolved {
                owner: owner.as_str().to_owned(),
                query_name: owner.query_name(),
            });
        // Keep the original rollback state through a chain of redirects.
        // The first isolated hop transfers ownership before draining requests.
        self.active_redirect = Some(match self.active_redirect.take() {
            Some(active) => ActiveRedirect {
                outcome: outcome.clone(),
                profile: profile.clone(),
                origin_session: active.origin_session.or(origin_session),
                established: false,
                srv,
                ..active
            },
            None => ActiveRedirect {
                outcome: outcome.clone(),
                profile: profile.clone(),
                previous_options: self.options.clone(),
                previous_origin: self.configuration_origin,
                origin_session,
                #[cfg(feature = "ordered-shutdown")]
                parked_publishes: ordered_disconnect::ReplayPublishes::new(),
                session_preserved: true,
                established: false,
                srv,
            },
        });
        let hop_preserved = self.apply_redirect_profile(profile);
        if let Some(active) = &mut self.active_redirect {
            active.session_preserved &= hop_preserved;
            if active.session_preserved {
                active.origin_session = None;
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the cancellation-safe SRV transition keeps lookup and state mutation together"
    )]
    async fn resolve_active_srv(&mut self) -> Result<(), ConnectionError> {
        let Some((owner, query_name)) =
            self.active_redirect
                .as_ref()
                .and_then(|active| match active.srv.as_ref()? {
                    SrvRedirectState::Unresolved { owner, query_name } => {
                        Some((owner.clone(), query_name.clone()))
                    }
                    SrvRedirectState::Resolved(_) => None,
                })
        else {
            return Ok(());
        };

        if self.redirect_shutdown_requested() {
            return Err(self.finish_redirected_shutdown());
        }

        let resolver = self.options.effective_srv_resolver();
        let records = match time::timeout(
            self.options.connect_timeout(),
            resolver.lookup(query_name),
        )
        .await
        {
            Ok(Some(Ok(records))) => records,
            Ok(Some(Err(source))) => {
                let outcome = self
                    .active_redirect
                    .as_ref()
                    .expect("the redirect remained active during SRV lookup")
                    .outcome
                    .clone();
                return Err(
                    self.redirect_failure(outcome, RedirectFailure::SrvLookup { owner, source })
                );
            }
            Ok(None) => {
                let outcome = self
                    .active_redirect
                    .as_ref()
                    .expect("the redirect remained active during SRV lookup")
                    .outcome
                    .clone();
                return Err(self
                    .redirect_failure(outcome, RedirectFailure::SrvResolverUnavailable { owner }));
            }
            Err(_) => {
                let outcome = self
                    .active_redirect
                    .as_ref()
                    .expect("the redirect remained active during SRV lookup")
                    .outcome
                    .clone();
                return Err(
                    self.redirect_failure(outcome, RedirectFailure::SrvLookupTimeout { owner })
                );
            }
        };

        let targets = match prepare_srv_targets(records, &mut rand::rng()) {
            Ok(targets) => targets,
            Err(error) => {
                let failure = match error {
                    SrvAnswerError::ServiceUnavailable => RedirectFailure::SrvServiceUnavailable {
                        owner: owner.clone(),
                    },
                    SrvAnswerError::TooMany { count } => RedirectFailure::SrvAnswerTooLarge {
                        owner: owner.clone(),
                        count,
                        max: MAX_SRV_TARGETS,
                    },
                    SrvAnswerError::NoUsableTargets { rejected } => {
                        RedirectFailure::SrvNoUsableTargets {
                            owner: owner.clone(),
                            rejected,
                        }
                    }
                };
                let outcome = self
                    .active_redirect
                    .as_ref()
                    .expect("the redirect remained active during SRV lookup")
                    .outcome
                    .clone();
                return Err(self.redirect_failure(outcome, failure));
            }
        };
        let candidate_count = targets.len();
        let active = self
            .active_redirect
            .as_mut()
            .expect("the redirect remained active during SRV lookup");
        active.srv = Some(SrvRedirectState::Resolved(SrvConnectionPlan {
            owner: owner.clone(),
            candidates: targets.into(),
            candidate_count,
            next_index: 1,
            current_index: None,
            current: None,
            attempted: 0,
        }));
        #[cfg(feature = "use-rustls-no-provider")]
        if matches!(
            &self.options.transport,
            Transport::Tls(crate::TlsConfiguration::Simple { .. })
        ) && let Err(error) = rumqttc_core::check_rustls_provider_cpu()
        {
            let outcome = active.outcome.clone();
            return Err(self.redirect_failure(
                outcome,
                RedirectFailure::FollowFailed(Box::new(error.into())),
            ));
        }
        if self.install_next_srv_candidate() {
            return Ok(());
        }

        let outcome = self
            .active_redirect
            .as_ref()
            .expect("the redirect remained active while selecting an SRV target")
            .outcome
            .clone();
        Err(self.redirect_failure(outcome, RedirectFailure::SrvAllTargetsVisited { owner }))
    }

    fn install_next_srv_candidate(&mut self) -> bool {
        loop {
            let Some((target, index, transport)) =
                self.active_redirect.as_mut().and_then(|active| {
                    let SrvRedirectState::Resolved(plan) = active.srv.as_mut()? else {
                        return None;
                    };
                    let target = plan.candidates.pop_front()?;
                    let index = plan.next_index;
                    plan.next_index += 1;
                    Some((target, index, active.profile.transport()))
                })
            else {
                return false;
            };
            let endpoint = normalized_profile_key(&target.target, target.port, &transport);
            if self.redirect_visited.contains(&endpoint) {
                continue;
            }
            self.redirect_visited.push(endpoint);
            self.options.broker = Broker::tcp(target.target.clone(), target.port);
            let active = self
                .active_redirect
                .as_mut()
                .expect("an SRV candidate requires an active redirect");
            let Some(SrvRedirectState::Resolved(plan)) = active.srv.as_mut() else {
                unreachable!("an installed SRV candidate requires a resolved plan");
            };
            plan.current_index = Some(index);
            plan.current = Some(target);
            plan.attempted += 1;
            return true;
        }
    }

    async fn establish_connection(&mut self) -> Result<Option<Event>, ConnectionError> {
        // External repair belongs between cleanup and reconnect, never to the new connection.
        self.reconnect_topic_aliases = None;
        self.resolve_active_srv().await?;
        loop {
            let result = self.establish_connection_attempt().await;
            let Some(active) = self.active_redirect.as_ref() else {
                return result;
            };
            if active.established || result.is_ok() {
                return result;
            }

            let error = result.expect_err("an unsuccessful redirect attempt has an error");
            #[cfg(feature = "session-recovery")]
            if matches!(&error, ConnectionError::SessionRecoveryPending) {
                return Err(error);
            }
            if matches!(&error, ConnectionError::RequestsDone) {
                return Err(error);
            }
            #[cfg(feature = "ordered-shutdown")]
            if matches!(&error, ConnectionError::OrderedDisconnect(_)) {
                return Err(error);
            }
            let terminal_failure = crate::TerminalTransportError::find(&error).is_some();
            #[cfg(feature = "use-rustls-no-provider")]
            let terminal_failure = terminal_failure || {
                let tls_error = match &error {
                    ConnectionError::Tls(error) => Some(error),
                    #[cfg(feature = "http-proxy")]
                    ConnectionError::Proxy(ProxyError::Tls(error)) => Some(error),
                    _ => None,
                };
                tls_error.is_some_and(rumqttc_core::GraviolaUnsupportedCpu::is_cause_of)
            };
            let phase = self.last_connect_failure_phase.take();
            let srv_failure = active.srv.is_some()
                && matches!(
                    phase,
                    Some(ConnectFailurePhase::TargetSetup | ConnectFailurePhase::Transport)
                );
            if srv_failure && !terminal_failure && self.install_next_srv_candidate() {
                continue;
            }

            let active = self
                .active_redirect
                .as_ref()
                .expect("the redirect remains active until failure restoration");
            let outcome = active.outcome.clone();
            let failure = if srv_failure && !terminal_failure {
                let Some(SrvRedirectState::Resolved(plan)) = active.srv.as_ref() else {
                    unreachable!("an SRV connection failure requires a resolved plan");
                };
                RedirectFailure::SrvTargetsExhausted {
                    owner: plan.owner.clone(),
                    attempted: plan.attempted,
                    last_error: Box::new(error),
                }
            } else {
                RedirectFailure::FollowFailed(Box::new(error))
            };
            return Err(self.redirect_failure(outcome, failure));
        }
    }

    async fn establish_connection_attempt(&mut self) -> Result<Option<Event>, ConnectionError> {
        let observation = self
            .connection_observation
            .as_ref()
            .map(crate::ConnectionObservation::begin_attempt);
        let result = self.establish_connection_attempt_observed().await;
        if let Some(observation) = observation {
            observation.finish(result.is_ok() && self.network.is_some());
        }
        result
    }

    async fn establish_connection_attempt_observed(
        &mut self,
    ) -> Result<Option<Event>, ConnectionError> {
        self.last_connect_failure_phase = None;
        self.prepare_session_for_connect();
        #[cfg(feature = "ordered-shutdown")]
        if self.disconnect_complete {
            return Err(crate::DisconnectNoticeError::SessionReset.into());
        }
        let session_load = self.load_persisted_session_if_needed().await?;

        #[cfg(feature = "tracing")]
        let attempt = {
            let attempt = self.telemetry.begin_attempt();
            crate::instrumentation::connection_attempt(attempt);
            attempt
        };

        self.effective_keep_alive = self.options.keep_alive;
        let timeout = self.options.connect_timeout();
        // Preserve Tokio's far-future overflow fallback and share one deadline with connectors.
        let connect_deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| time::sleep(timeout).deadline());
        let (network, connack) =
            match connect(&mut self.options, &mut self.state, connect_deadline).await {
                Ok(connection) => connection,
                Err(failure) => {
                    // Redirect failure may synchronously restore the origin using
                    // the same publish budget as this provisional checkpoint.
                    drop(session_load);
                    let outcome = self.connect_redirect(
                        failure,
                        #[cfg(feature = "tracing")]
                        attempt,
                    )?;
                    if let Some(event) = self.state.events.pop_front() {
                        self.observe_redirect_transition();
                        self.pending_server_redirect =
                            Some(PendingServerRedirect::HandshakeEvents(outcome));
                        return Ok(Some(event));
                    }
                    #[cfg(feature = "async-redirect")]
                    return self.decide_redirect(outcome).await.map(Some);
                    #[cfg(not(feature = "async-redirect"))]
                    return self.handle_redirect_outcome(outcome).map(Some);
                }
            };
        self.last_connect_failure_phase = Some(ConnectFailurePhase::MqttHandshake);

        let (network, reconciliation) = self
            .accept_connack(
                network,
                &connack,
                session_load,
                connect_deadline,
                #[cfg(feature = "tracing")]
                attempt,
            )
            .await?;
        let Some(network) = network else {
            // A session reset already finished ordered shutdown. Deliver the
            // accepted CONNACK without advertising a live connection.
            return Ok(self.state.events.pop_front());
        };
        self.install_connection(network, &connack, reconciliation);

        #[cfg(feature = "tracing")]
        {
            self.telemetry.mark_connection_established();
            crate::instrumentation::connection_established(
                attempt,
                reconciliation.diagnostics(connack.session_present),
            );
        }

        self.last_connect_failure_phase = None;
        Ok(None)
    }

    fn install_connection(
        &mut self,
        network: Network,
        connack: &ConnAck,
        reconciliation: SessionReconciliation,
    ) {
        if let Some(admission) = &self.publish_admission {
            admission.install_connack(connack);
        }
        self.apply_connack_keep_alive(connack);

        if !self.broker_only_session_resume && !self.has_local_session_state() {
            self.session = SessionOwnership::Installed(SessionIdentity::new(&self.options));
        }
        if !reconciliation.is_fresh() {
            self.restore_resumed_origin_qos2();
            self.prioritize_replay_pubrel();
        }
        self.network = Some(network);
        #[cfg(feature = "session-recovery")]
        self.recovery.establish(
            self.options.client_id(),
            self.options.session_store_scope().to_owned(),
        );
        self.connack_session = Some(reconciliation.diagnostics(connack.session_present));

        self.record_established_redirect(reconciliation.resumed_local_session());

        if self.keepalive_timeout.is_none() && !self.effective_keep_alive.is_zero() {
            self.keepalive_timeout = Some(Box::pin(time::sleep(self.effective_keep_alive)));
        }
    }

    async fn accept_connack(
        &mut self,
        network: Network,
        connack: &ConnAck,
        session_load: SessionLoad,
        connect_deadline: Instant,
        #[cfg(feature = "tracing")] attempt: crate::instrumentation::AttemptContext,
    ) -> Result<(Option<Network>, SessionReconciliation), ConnectionError> {
        self.apply_connack_session_expiry_interval(connack);

        let mut network = Some(network);
        // Only a matching resume can expire local work. A fresh CONNACK
        // already invalidates it, and a refused CONNECT never reaches here.
        let expire_on_failure = connack.session_present
            && self.effective_session_expiry_interval.unwrap_or(0) == 0
            && !self.options.clean_start()
            && self.session.identity().matches(&self.options)
            && (self.session.installed().is_some() || !matches!(session_load, SessionLoad::Ready));
        let mut guard = ConnAckGuard {
            eventloop: self,
            expire_on_failure,
            armed: true,
        };
        let result = guard
            .eventloop
            .reconcile_connack_session_and_persisted_state(connack, session_load, &mut network)
            .await;
        #[cfg(feature = "tracing")]
        let result = result.inspect_err(|error| {
            crate::instrumentation::connection_attempt_failed(
                attempt,
                "session_reconciliation",
                error,
            );
        });
        let reconciliation = result?;
        let verification = guard
            .eventloop
            .verify_connack_authentication(connack, connect_deadline)
            .await;
        let verification = verification.and_then(|()| {
            guard
                .eventloop
                .state
                .handle_incoming_packet_with_effects(Incoming::ConnAck(connack.clone()))
                .map_err(ConnectionError::MqttState)
        });
        #[cfg(feature = "tracing")]
        let verification = verification.inspect_err(|error| {
            crate::instrumentation::connection_attempt_failed(attempt, "mqtt_handshake", error);
        });
        verification?;
        guard.armed = false;
        Ok((network, reconciliation))
    }

    fn connect_redirect(
        &mut self,
        failure: ConnectFailure,
        #[cfg(feature = "tracing")] attempt: crate::instrumentation::AttemptContext,
    ) -> Result<RedirectOutcome, ConnectionError> {
        self.last_connect_failure_phase = Some(failure.phase);
        #[cfg(feature = "tracing")]
        crate::instrumentation::connection_attempt_failed(
            attempt,
            failure.phase.as_str(),
            &failure.error,
        );
        if let ConnectionError::Redirect(redirect) = failure.error {
            // Recovery pins identity/store scope; never apply a redirect profile
            // while its producer barrier is held, including an active candidate.
            #[cfg(feature = "session-recovery")]
            if self.recovery.requested() {
                return Err(ConnectionError::SessionRecoveryInvalid);
            }
            return Ok(redirect.outcome);
        }
        Err(failure.error)
    }

    fn record_established_redirect(&mut self, session_resumed: bool) {
        if let Some(active) = self.active_redirect.as_mut() {
            let first_connection = !active.established;
            active.established = true;
            if first_connection {
                self.finish_redirect_controls(session_resumed);
            }
            self.last_redirect_diagnostics = Some(self.diagnostics().redirect);
        }
        if self
            .active_redirect
            .as_ref()
            .is_some_and(|active| active.outcome.reason == RedirectReason::ServerMoved)
        {
            #[cfg(feature = "ordered-shutdown")]
            if self.has_parked_publishes() {
                self.publish_ledger
                    .record_failure(PublishNoticeError::Redirected);
            }
            self.active_redirect = None;
            self.redirect_attempts = 0;
            self.redirect_selected_reference = None;
            self.redirect_visited.clear();
        }
    }

    async fn verify_connack_authentication(
        &mut self,
        connack: &ConnAck,
        connect_deadline: Instant,
    ) -> Result<(), ConnectionError> {
        // Session reconciliation is outside the historical transport/handshake
        // budget. Only asynchronous authentication needs final verification to
        // remain within that same budget before committing CONNACK success.
        if !self.state.needs_async_connack_verification() {
            return Ok(());
        }
        time::timeout_at(connect_deadline, async {
            if Instant::now() >= connect_deadline {
                std::future::pending::<()>().await;
            }
            let result = self
                .state
                .verify_connack_authentication_async(connack)
                .await;
            if result.is_ok() && Instant::now() >= connect_deadline {
                // Tokio polls the inner future first. Keep an expired result pending
                // so the enclosing timer reports Timeout before any success is committed.
                std::future::pending::<()>().await;
            }
            result
        })
        .await
        .map_err(ConnectionError::Timeout)?
        .map_err(ConnectionError::MqttState)
    }

    async fn reconcile_connack_session_and_persisted_state(
        &mut self,
        connack: &ConnAck,
        load: SessionLoad,
        network: &mut Option<Network>,
    ) -> Result<SessionReconciliation, ConnectionError> {
        if !connack.session_present {
            // Release any provisional reservations before reopening admission.
            #[cfg(feature = "bounded-publish")]
            let recovery_pending = !matches!(load, SessionLoad::Ready);
            drop(load);
            let reconciliation = self.reconcile_connack_session(false)?;
            if self.disconnect_complete {
                // There will be no reconnect to retry a cancelled clear.
                // Drop the transport first and let terminal polls finish it.
                network.take();
                self.session_store.defer_clear(&self.options);
                self.session_store.finish_deferred().await?;
            } else {
                self.clear_persisted_session_or_block_reload().await?;
            }
            #[cfg(feature = "bounded-publish")]
            if recovery_pending {
                self.finish_publish_recovery();
            }
            return Ok(reconciliation);
        }

        match load {
            SessionLoad::Ready => {}
            SessionLoad::Unreplayable(error) => return Err(error.into()),
            SessionLoad::Filtered {
                store,
                key,
                mut replay,
            } => {
                // CONNECT can adopt a server-assigned client identifier.
                if !self.session.identity().matches(&self.options) {
                    return Err(ConnectionError::SessionStateMismatch {
                        clean_start: self.options.clean_start(),
                        session_present: true,
                    });
                }
                replay.session.session_expiry_interval = self.effective_session_expiry_interval;
                let replay = replay.save_filtered(store.as_ref(), &key).await?;
                self.install_loaded_session(key, replay);
            }
        }
        let reconciliation = self.reconcile_connack_session(true)?;
        MqttState::validate_qos2_replay(connack, self.buffered_replay_requests())?;
        Ok(reconciliation)
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_network_result(
        &mut self,
        result: Result<Event, ConnectionError>,
    ) -> Result<Event, ConnectionError> {
        if matches!(
            &result,
            Err(ConnectionError::MqttState(StateError::ServerRedirect(_)))
        ) {
            self.observe_redirect_transition();
        }
        // A transport failure can arrive while waiting for the next AUTH packet.
        // Fail that exchange before reconnect cleanup clears its lifecycle event.
        // Redirect transitions retain their own failure reason and cleanup path.
        if let Err(error) = &result
            && !matches!(
                error,
                ConnectionError::RequestsDone
                    | ConnectionError::Redirect(_)
                    | ConnectionError::MqttState(StateError::ServerRedirect(_))
            )
        {
            self.state.fail_auth_exchange_due_to_connection_closed();
        }
        // Broker DISCONNECT and local authentication failures queue terminal events.
        // Deliver the queued packet details and lifecycle events before cleanup clears them.
        let drain_events = matches!(
            &result,
            Err(ConnectionError::MqttState(
                StateError::ServerDisconnect { .. }
            ))
        ) || (result.is_err()
            && self
                .state
                .events
                .iter()
                .any(|event| matches!(event, Event::Auth(AuthEvent::Failed { .. }))));
        if drain_events && let Some(event) = self.state.events.pop_front() {
            let Err(error) = result else {
                unreachable!("deferred connection result must be an error")
            };
            self.pending_connection_error = Some(Box::new(error));
            return Ok(event);
        }

        #[cfg(not(feature = "ordered-shutdown"))]
        match result {
            Ok(v) => Ok(v),
            Err(ConnectionError::MqttState(StateError::ServerRedirect(outcome))) => {
                if let Some(event) = self.state.events.pop_front() {
                    self.pending_server_redirect =
                        Some(PendingServerRedirect::DrainEvents(outcome));
                    return Ok(event);
                }
                self.complete_server_redirect(outcome, true).await
            }
            Err(ConnectionError::DisconnectTimeout) => {
                let error = ConnectionError::DisconnectTimeout;
                #[cfg(feature = "tracing")]
                {
                    crate::instrumentation::connection_lost(
                        self.telemetry.last_attempt(),
                        &error,
                        &self.diagnostics(),
                    );
                }
                #[cfg(not(feature = "tracing"))]
                warn!(
                    "Graceful disconnect timed out before outbound protocol state drained: {}; \
                     pending={}, queued={}, requests_rx={}, control_requests_rx={}",
                    self.state.outbound_drain_diagnostics(),
                    self.pending.len(),
                    self.queued.len(),
                    self.requests_rx.len(),
                    self.control_requests_rx.len()
                );
                // The timeout closes the network without sending DISCONNECT. Normalize
                // all in-flight protocol state into replay envelopes before replacing
                // the durable checkpoint, then discard terminal in-memory work.
                self.clean_with_notice_reason(NoticeFailureReason::SessionReset);
                self.disconnect_complete = true;
                self.checkpoint_after_connection_loss().await?;
                self.drop_unprocessed_requests();
                Err(error)
            }
            Err(e) => {
                #[cfg(feature = "tracing")]
                crate::instrumentation::connection_lost(
                    self.telemetry.last_attempt(),
                    &e,
                    &self.diagnostics(),
                );
                if self.clean_after_deferred_redirect_failure() {
                    return Err(e);
                }
                // MQTT requires that packets pending acknowledgement should be republished on session resume.
                // Move pending messages from state to eventloop.
                let restoring_isolated_redirect = self
                    .active_redirect
                    .as_ref()
                    .is_some_and(|active| active.established && !active.session_preserved);
                if restoring_isolated_redirect {
                    self.clean_with_notice_reason(NoticeFailureReason::Redirected);
                } else {
                    self.clean_with_notice_reason(NoticeFailureReason::SessionReset);
                }
                let checkpoint = self.checkpoint_after_connection_loss().await;
                let restore_temporary_origin = self
                    .active_redirect
                    .as_ref()
                    .is_some_and(|active| active.established);
                if restore_temporary_origin {
                    self.restore_redirect_origin()?;
                }
                checkpoint?;
                Err(e)
            }
        }

        #[cfg(feature = "ordered-shutdown")]
        match result {
            Ok(v) => Ok(v),
            Err(ConnectionError::DisconnectTimeout) if self.requests_rx.gate().has_fence() => {
                Err(ConnectionError::DisconnectTimeout)
            }
            Err(ConnectionError::MqttState(StateError::ServerRedirect(outcome))) => {
                if let Some(event) = self.state.events.pop_front() {
                    self.pending_server_redirect =
                        Some(PendingServerRedirect::DrainEvents(outcome));
                    return Ok(event);
                }
                self.complete_server_redirect(outcome, true).await
            }
            Err(ConnectionError::DisconnectTimeout) => {
                let error = ConnectionError::DisconnectTimeout;
                #[cfg(feature = "tracing")]
                {
                    crate::instrumentation::connection_lost(
                        self.telemetry.last_attempt(),
                        &error,
                        &self.diagnostics(),
                    );
                }
                #[cfg(not(feature = "tracing"))]
                warn!(
                    "Graceful disconnect timed out before outbound protocol state drained: {}; \
                     pending={}, queued={}, requests_rx={}, control_requests_rx={}",
                    self.state.outbound_drain_diagnostics(),
                    self.pending.len(),
                    self.queued.len(),
                    self.requests_rx.len(),
                    self.control_requests_rx.len()
                );
                // The timeout closes the network without sending DISCONNECT. Normalize
                // all in-flight protocol state into replay envelopes before replacing
                // the durable checkpoint, then discard terminal in-memory work.
                self.requests_rx.gate().terminate();
                self.clean_with_notice_reason(NoticeFailureReason::SessionReset);
                self.disconnect_complete = true;
                self.checkpoint_after_connection_loss().await?;
                self.drop_unprocessed_requests();
                Err(error)
            }
            Err(e) => {
                #[cfg(feature = "tracing")]
                crate::instrumentation::connection_lost(
                    self.telemetry.last_attempt(),
                    &e,
                    &self.diagnostics(),
                );
                if self.clean_after_deferred_redirect_failure() {
                    return Err(e);
                }
                // MQTT requires that packets pending acknowledgement should be republished on session resume.
                // Move pending messages from state to eventloop.
                let restoring_isolated_redirect = self
                    .active_redirect
                    .as_ref()
                    .is_some_and(|active| active.established && !active.session_preserved);
                if restoring_isolated_redirect {
                    self.clean_with_notice_reason(NoticeFailureReason::Redirected);
                } else {
                    self.clean_with_notice_reason(NoticeFailureReason::SessionReset);
                }
                let checkpoint = self.checkpoint_after_connection_loss().await;
                let restore_temporary_origin = self
                    .active_redirect
                    .as_ref()
                    .is_some_and(|active| active.established);
                if restore_temporary_origin {
                    self.restore_redirect_origin()?;
                }
                checkpoint?;
                Err(e)
            }
        }
    }

    async fn complete_server_redirect(
        &mut self,
        outcome: RedirectOutcome,
        cleanup_required: bool,
    ) -> Result<Event, ConnectionError> {
        #[cfg(feature = "ordered-shutdown")]
        if self.requests_rx.gate().has_fence() {
            return Err(crate::DisconnectNoticeError::Redirected.into());
        }

        self.pending_redirect_shutdown |= self.redirect_shutdown_requested();
        if cleanup_required {
            #[cfg(feature = "tracing")]
            crate::instrumentation::connection_lost(
                self.telemetry.last_attempt(),
                &ConnectionError::MqttState(StateError::ServerRedirect(outcome.clone())),
                &self.diagnostics(),
            );
            self.clean_with_notice_reason(NoticeFailureReason::Redirected);
        }
        // A redirect can span polls. If the caller selected a new session,
        // discard the old state before applying the redirect policy and
        // leave the newly selected checkpoint intact.
        if !self.session.identity().matches(&self.options) {
            self.prepare_session_for_connect();
        } else {
            self.pending_server_redirect = Some(PendingServerRedirect::Checkpoint(outcome.clone()));
            self.checkpoint_after_connection_loss().await?;
            self.pending_server_redirect = None;
        }
        if self.pending_redirect_shutdown {
            return Err(self.finish_redirected_shutdown());
        }
        #[cfg(feature = "async-redirect")]
        return self.decide_redirect(outcome).await;
        #[cfg(not(feature = "async-redirect"))]
        self.handle_redirect_outcome(outcome)
    }

    /// Yields Next notification or outgoing request and periodically pings
    /// the broker. Continuing to poll will reconnect to the broker if there is
    /// a disconnection.
    /// **NOTE** Don't block this while iterating
    ///
    /// # Errors
    ///
    /// Returns a [`ConnectionError`] if connecting, reading, writing, or
    /// protocol handling fails.
    ///
    /// # Panics
    ///
    /// Panics if a pending server redirect is expected but missing.
    async fn poll_inner(&mut self) -> Result<Event, ConnectionError> {
        self.session_store.finish_deferred().await?;
        let result = self.poll_once().await;
        if self.session_store.deferred.is_some() {
            self.session_store.start_deferred();
        }
        if matches!(result, Err(ConnectionError::RequestsDone)) {
            self.reconnect_topic_aliases = None;
            if let Some(admission) = &self.publish_admission {
                admission.close();
            }
        }
        result
    }

    async fn poll_once(&mut self) -> Result<Event, ConnectionError> {
        if self.disconnect_complete {
            #[cfg(feature = "ordered-shutdown")]
            self.requests_rx.gate().terminate();
            return Err(ConnectionError::RequestsDone);
        }

        if self.pending_connection_error.is_some() {
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }
            let error = self
                .pending_connection_error
                .take()
                .expect("pending connection error must be present");
            return self.handle_network_result(Err(*error)).await;
        }

        if self.pending_server_redirect.is_some() {
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }
            let pending = self
                .pending_server_redirect
                .take()
                .expect("pending redirect must be present");
            let (outcome, cleanup_required) = match pending {
                PendingServerRedirect::HandshakeEvents(outcome) => {
                    #[cfg(feature = "async-redirect")]
                    return self.decide_redirect(outcome).await;
                    #[cfg(not(feature = "async-redirect"))]
                    return self.handle_redirect_outcome(outcome);
                }
                #[cfg(feature = "async-redirect")]
                PendingServerRedirect::Interrupted(outcome) => {
                    self.check_redirect_completion()?;
                    return Err(self.redirect_failure(
                        outcome,
                        RedirectFailure::Target(crate::RedirectPolicyFailure::Callback.into()),
                    ));
                }
                PendingServerRedirect::DrainEvents(outcome) => (outcome, true),
                PendingServerRedirect::Checkpoint(outcome) => (outcome, false),
            };
            return self
                .complete_server_redirect(outcome, cleanup_required)
                .await;
        }

        if self.network.is_none() {
            if let Ok(envelope) = self.immediate_disconnect_rx.try_recv() {
                #[cfg(feature = "ordered-shutdown")]
                self.requests_rx.gate().terminate();
                #[cfg(feature = "ordered-shutdown")]
                if self.requests_rx.gate().has_fence() {
                    self.finish_ordered(Err(crate::DisconnectNoticeError::SupersededByImmediate));
                    self.discard_shutdown_work(true);
                    self.shutdown_phase = crate::ShutdownPhase::Failed;
                }

                self.disconnect_complete = true;
                drop(envelope.notice);
                return Err(ConnectionError::RequestsDone);
            }
            if let Some(event) = self.establish_connection().await? {
                return Ok(event);
            }
        }

        #[cfg(feature = "session-recovery")]
        if self.recovery.requested() {
            return Err(ConnectionError::SessionRecoveryPending);
        }
        let result = self.select().await;
        if let Some(admission) = &self.publish_admission {
            admission.notify_progress();
        }
        self.handle_network_result(result).await
    }

    /// Converts this event loop into an async [`Stream`](futures_core::Stream).
    ///
    /// The stream owns and drives the event loop by repeatedly calling [`poll`](Self::poll).
    /// This is an integration adapter for APIs and codebases that work with streams;
    /// direct [`poll`](Self::poll) calls can still be used with `tokio::select!`.
    ///
    /// [`ConnectionError::RequestsDone`] terminates the stream; all other poll results,
    /// including connection errors, are yielded as stream items. Continue polling after
    /// those errors to allow the event loop to reconnect.
    ///
    /// Fallible-stream combinators such as `TryStreamExt::try_for_each` stop on the first
    /// error. Use them only when fail-fast behavior is intended.
    #[cfg(feature = "stream")]
    #[cfg_attr(docsrs, doc(cfg(feature = "stream")))]
    pub fn into_stream(self) -> impl futures_core::Stream<Item = Result<Event, ConnectionError>> {
        futures_util::stream::unfold(self, |mut eventloop| async move {
            match eventloop.poll().await {
                Err(ConnectionError::RequestsDone) => None,
                result => Some((result, eventloop)),
            }
        })
    }

    /// Select on network and requests and generate keepalive pings when necessary.
    ///
    /// # Lifecycle invariant
    ///
    /// This connected-only driver is called by [`Self::poll`] only after a network has been
    /// established. Connection errors return to `poll`, which normalizes the lifecycle through
    /// [`Self::handle_network_result`] before another establishment attempt.
    async fn select(&mut self) -> Result<Event, ConnectionError> {
        let mut scan = SchedulerScan::default();
        let mut replay_remaining = MAX_REPLAY_ADMISSIONS_PER_TURN;
        loop {
            #[cfg(feature = "ordered-shutdown")]
            self.ensure_ordered_deadline()?;
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }

            if let Ok(envelope) = self.immediate_disconnect_rx.try_recv() {
                return self.handle_immediate_disconnect(envelope).await;
            }

            if self.all_request_sources_drained() {
                return Err(ConnectionError::RequestsDone);
            }

            self.check_keepalive_scan_timeout()?;

            if self.pending_disconnect.is_none() && self.handle_ready_requests(&mut scan).await? {
                if let Some(event) = self.state.events.pop_front() {
                    return Ok(event);
                }
                continue;
            }

            if self.pending_disconnect.is_some() {
                #[cfg(not(feature = "ordered-shutdown"))]
                let drained = self.state.outbound_requests_drained();
                #[cfg(feature = "ordered-shutdown")]
                let drained = if self.ordered_packet.is_some() {
                    self.ordered_publishes_complete()?
                } else {
                    self.state.outbound_requests_drained()
                };
                if drained {
                    return self.send_pending_disconnect().await;
                }
                if let Some(event) = self.poll_disconnect_drain().await? {
                    return Ok(event);
                }
                continue;
            }

            let pending_before = self.pending.len();
            let from_pending = pending_before != 0;
            match self.next_ready().await {
                PollReady::Immediate(envelope) => {
                    return self.handle_immediate_disconnect(envelope).await;
                }
                PollReady::Control(envelope) if from_pending => {
                    self.defer_control_during_replay(envelope);
                }
                PollReady::Control(envelope) => {
                    self.try_admit_existing_normal_requests(self.requests_rx.len(), false);
                    self.queued.push_back(envelope);
                }
                PollReady::Request(Ok(envelope)) if from_pending => {
                    self.admit_normal_request_batch(envelope, Some(replay_remaining));
                    replay_remaining -= pending_before - self.pending.len();
                }
                PollReady::ControlSnapshot => {
                    let limit = self.deferred_control_requests.min(replay_remaining);
                    let already_eligible = matches!(
                        self.pending.back().map(|envelope| envelope.replay_delay),
                        Some(ReplayDelay::DeferredControl {
                            buffered_requests_eligible: true
                        })
                    );
                    let (admitted, completed_chunk) =
                        self.try_admit_existing_normal_requests(limit, already_eligible);
                    self.deferred_control_requests = if completed_chunk {
                        self.deferred_control_requests - admitted
                    } else {
                        0
                    };
                    replay_remaining -= admitted;
                }
                PollReady::Request(Ok(envelope)) => {
                    self.admit_normal_request_batch(envelope, None);
                }
                PollReady::Closed | PollReady::Request(Err(_)) => {}
                PollReady::Network(first) => return self.handle_network_read(first).await,
                PollReady::KeepAlive => return self.handle_keepalive_ping().await,
            }
            if replay_remaining == 0 {
                // Yield even when the executor supplies no Tokio task budget.
                self.next_poll_source = PollSource::Network;
                tokio::task::yield_now().await;
                replay_remaining = MAX_REPLAY_ADMISSIONS_PER_TURN;
            }
        }
    }

    /// Prioritize immediate disconnect, then prefer control over normal requests
    /// within a shared burst budget so incoming packets and keepalive get a turn.
    /// Only frame acquisition participates in arbitration; protocol transitions
    /// and response writes finish after the winning read.
    async fn next_ready(&mut self) -> PollReady {
        let requests_enabled = (!self.pending.is_empty()
            || self.normal_request_admission_allowed())
            && (!self.pending.is_empty()
                || !self.requests_rx.is_empty()
                || !self.requests_rx.is_disconnected());
        // A buffered request needs no receive/read/timer futures. Preserve
        // control priority and the same burst budget before taking this path.
        if requests_enabled
            && self.pending.is_empty()
            && matches!(self.next_poll_source, PollSource::Request(_))
        {
            if let Ok(envelope) = self.immediate_disconnect_rx.try_recv() {
                return PollReady::Immediate(envelope);
            }
            if let Ok(envelope) = self.control_requests_rx.try_recv() {
                self.next_poll_source = self.next_poll_source.after_ready();
                return PollReady::Control(envelope);
            }
            if let Ok(envelope) = self.requests_rx.try_recv() {
                if let Some(admission) = &self.publish_admission {
                    admission.notify_progress();
                }
                self.next_poll_source = self.next_poll_source.after_ready();
                return PollReady::Request(Ok(envelope));
            }
        }
        let immediate_enabled = !self.immediate_disconnect_rx.is_disconnected();
        // Observe a control before replay progresses, including with zero throttle.
        let control_enabled = self.pending.back().is_none_or(|envelope| {
            !matches!(envelope.replay_delay, ReplayDelay::DeferredControl { .. })
        }) && (!self.control_requests_rx.is_empty()
            || !self.control_requests_rx.is_disconnected());
        let control_snapshot_ready = self.deferred_control_requests != 0 && self.pending.len() == 1;
        let keepalive_enabled =
            self.keepalive_timeout.is_some() && !self.effective_keep_alive.is_zero();
        let keepalive = &mut self.keepalive_timeout;
        let mut immediate = std::pin::pin!(self.immediate_disconnect_rx.recv_async());
        let mut control = std::pin::pin!(self.control_requests_rx.recv_async());
        let mut request = std::pin::pin!(Self::next_request(
            &mut self.pending,
            &mut self.pending_wait_started,
            &self.requests_rx,
            self.options.pending_throttle,
            self.publish_admission.as_deref(),
        ));
        let mut network = std::pin::pin!(
            self.network
                .as_mut()
                .expect("connected network")
                .read_frame()
        );
        let mut reclaim = std::pin::pin!(self.state.ack_tracking.reclaim_idle().fuse());
        let next_source = &mut self.next_poll_source;
        poll_fn(|cx| {
            if immediate_enabled && let Poll::Ready(result) = immediate.as_mut().poll(cx) {
                return Poll::Ready(result.map_or(PollReady::Closed, PollReady::Immediate));
            }
            let _ = reclaim.as_mut().poll(cx);
            let mut source = *next_source;
            for _ in 0..3 {
                let ready = match source {
                    PollSource::Request(_) => {
                        if control_enabled && let Poll::Ready(result) = control.as_mut().poll(cx) {
                            Poll::Ready(result.map_or(PollReady::Closed, PollReady::Control))
                        } else if control_snapshot_ready {
                            Poll::Ready(PollReady::ControlSnapshot)
                        } else if requests_enabled {
                            request.as_mut().poll(cx).map(PollReady::Request)
                        } else {
                            Poll::Pending
                        }
                    }
                    PollSource::Network => network.as_mut().poll(cx).map(PollReady::Network),
                    PollSource::KeepAlive if keepalive_enabled => keepalive
                        .as_mut()
                        .expect("enabled keepalive")
                        .as_mut()
                        .poll(cx)
                        .map(|()| PollReady::KeepAlive),
                    PollSource::KeepAlive => Poll::Pending,
                };
                if ready.is_ready() {
                    *next_source = source.after_ready();
                    return ready;
                }
                source = source.next();
            }
            Poll::Pending
        })
        .await
    }

    fn response_write_deadline(&self) -> Instant {
        Instant::now()
            .checked_add(Duration::from_secs(
                self.options.network_options.connection_timeout(),
            ))
            // Match Tokio's far-future clamp only when the configured duration overflows.
            .unwrap_or_else(|| time::sleep(Duration::MAX).deadline())
    }

    fn close_timed_out_transport(&mut self) {
        self.network = None;
        self.keepalive_timeout = None;
        self.keepalive_scan_deadline = None;
        self.connack_session = None;
    }

    fn defer_connection_error(&mut self, error: ConnectionError) -> Result<Event, ConnectionError> {
        // Redirects retain their own event-draining lifecycle and connection transition.
        if matches!(
            &error,
            ConnectionError::MqttState(StateError::ServerRedirect(_))
        ) {
            return Err(error);
        }
        if matches!(&error, ConnectionError::MqttState(StateError::Io(source)) if source.kind() == io::ErrorKind::TimedOut)
            || matches!(&error, ConnectionError::DisconnectTimeout)
        {
            self.close_timed_out_transport();
        }
        if let Some(event) = self.state.events.pop_front() {
            self.pending_connection_error = Some(Box::new(error));
            Ok(event)
        } else {
            Err(error)
        }
    }

    async fn read_network_batch(
        &mut self,
        first: IncomingFrame,
        read_batch_size: usize,
        deadline: Instant,
    ) -> Result<(), ConnectionError> {
        let deadline = self
            .keepalive_scan_deadline
            .map_or(deadline, |scan_deadline| scan_deadline.min(deadline));
        let guard = ResponseWriteDeadlineGuard::new(self, deadline);
        let eventloop = &mut *guard.eventloop;
        let network = eventloop.network.as_mut().expect("connected network");
        // Only the low-level I/O awaits expire. The batch itself remains alive,
        // retaining protocol state and collected notices through error completion.
        let batch = network
            .readb_from(first, &mut eventloop.state, read_batch_size)
            .await;
        if matches!(&batch, Err(error) if matches!(&error.source, StateError::Io(source) if source.kind() == io::ErrorKind::TimedOut))
        {
            eventloop.close_timed_out_transport();
        }
        let result = eventloop.complete_network_read(batch).await;
        if matches!(&result, Err(ConnectionError::MqttState(StateError::Io(source))) if source.kind() == io::ErrorKind::TimedOut)
        {
            eventloop.close_timed_out_transport();
        }
        result
    }

    async fn handle_network_read(
        &mut self,
        first: IncomingFrame,
    ) -> Result<Event, ConnectionError> {
        let read_batch_size = self.effective_read_batch_size();
        let deadline = self.response_write_deadline();
        match self
            .read_network_batch(first, read_batch_size, deadline)
            .await
        {
            Ok(()) => Ok(self
                .state
                .events
                .pop_front()
                .expect("successful network read must queue an event")),
            Err(error) => self.defer_connection_error(error),
        }
    }

    async fn complete_network_read(
        &mut self,
        batch: Result<ReadBatch, ReadBatchError>,
    ) -> Result<(), ConnectionError> {
        let batch = match batch {
            Ok(batch) => batch,
            Err(err) => return Err(self.complete_failed_read_batch(err).await),
        };
        self.complete_read_batch(batch).await?;
        Ok(())
    }

    async fn handle_keepalive_ping(&mut self) -> Result<Event, ConnectionError> {
        let awaiting_pingresp = self.state.await_pingresp();
        match self.handle_keepalive_ping_inner().await {
            Err(error) if awaiting_pingresp => self.defer_connection_error(error),
            result => result,
        }
    }

    fn check_keepalive_scan_timeout(&mut self) -> Result<(), ConnectionError> {
        let Some(deadline) = self.keepalive_scan_deadline else {
            return Ok(());
        };
        if !self.state.await_pingresp() || self.effective_keep_alive.is_zero() {
            self.keepalive_scan_deadline = None;
        } else if Instant::now() >= deadline {
            return Err(StateError::AwaitPingResp.into());
        }
        Ok(())
    }

    async fn scan_keepalive_response(&mut self) -> Result<Option<Event>, ConnectionError> {
        // Keep one absolute response budget across polls. The packet cap only
        // bounds each turn's work and queued events; it cannot prove absence.
        const MAX_READY_PACKETS: usize = 128;
        let deadline = self
            .keepalive_scan_deadline
            .unwrap_or_else(|| self.response_write_deadline());
        self.keepalive_scan_deadline = Some(deadline);
        for _ in 0..MAX_READY_PACKETS {
            // A readiness probe must not mistake a cooperative yield for
            // an unreadable socket. Processing and writes still cooperate.
            let Some(first) = tokio::task::unconstrained(
                self.network
                    .as_mut()
                    .expect("connected event loop must have an active network")
                    .read_frame(),
            )
            .now_or_never() else {
                return Ok(None);
            };
            self.read_network_batch(first, 1, deadline).await?;
            if !self.state.await_pingresp() {
                self.keepalive_scan_deadline = None;
                break;
            }
        }
        // Deliver committed events before resuming an unfinished scan. The
        // expired keepalive timer stays eligible for fair arbitration.
        Ok(Some(
            self.state
                .events
                .pop_front()
                .expect("successful network read must queue an event"),
        ))
    }

    async fn handle_keepalive_ping_inner(&mut self) -> Result<Event, ConnectionError> {
        self.check_keepalive_scan_timeout()?;
        // Fair arbitration can select an expired timer before a readable PINGRESP.
        if self.state.await_pingresp()
            && let Some(event) = self.scan_keepalive_response().await?
        {
            return Ok(event);
        }
        let (outgoing, _flush_notice) = self
            .state
            .handle_outgoing_packet_with_notice(Request::PingReq, None)?;
        if let Some(outgoing) = outgoing {
            self.network
                .as_mut()
                .expect("connected event loop must have an active network")
                .write(outgoing)
                .await?;
        }
        self.flush_network().await?;
        self.reset_keepalive_timeout();
        Ok(self
            .state
            .events
            .pop_front()
            .expect("successful ping transition must queue an event"))
    }

    async fn handle_immediate_disconnect(
        &mut self,
        envelope: RequestEnvelope,
    ) -> Result<Event, ConnectionError> {
        #[cfg(feature = "ordered-shutdown")]
        self.requests_rx.gate().terminate();

        #[cfg(feature = "ordered-shutdown")]
        if self.requests_rx.gate().has_fence() {
            self.finish_ordered(Err(crate::DisconnectNoticeError::SupersededByImmediate));
            self.discard_shutdown_work(true);
            self.shutdown_phase = crate::ShutdownPhase::Failed;
        }

        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;
        self.handle_request_internal(
            envelope,
            &mut should_flush,
            &mut qos0_notices,
            &mut checkpoint_action,
        )
        .await?;
        self.flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await?;
        Ok(self
            .state
            .events
            .pop_front()
            .expect("immediate disconnect transition must queue an event"))
    }

    async fn handle_ready_requests(
        &mut self,
        scan: &mut SchedulerScan,
    ) -> Result<bool, ConnectionError> {
        let Some(envelope) = self
            .queued
            .pop_next_from(scan, |envelope| classify_envelope(&self.state, envelope))
        else {
            return Ok(false);
        };

        if self.deferred_control_requests != 0 {
            // A ready replay request made the buffered prefix eligible before
            // sending it could fill the window. Keep that decision for this snapshot.
            self.pending
                .back_mut()
                .expect("deferred control")
                .replay_delay = ReplayDelay::DeferredControl {
                buffered_requests_eligible: true,
            };
        }

        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        match self
            .handle_request_internal(
                envelope,
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await?
        {
            BatchControl::Continue => {
                for _ in 1..self.options.max_request_batch.max(1) {
                    let Some(envelope) = self.next_scheduled_request() else {
                        break;
                    };

                    match self
                        .handle_request_internal(
                            envelope,
                            &mut should_flush,
                            &mut qos0_notices,
                            &mut checkpoint_action,
                        )
                        .await?
                    {
                        BatchControl::Continue => {}
                        BatchControl::Stop => break,
                    }
                }
            }
            BatchControl::Stop => {}
        }

        self.flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await?;
        Ok(true)
    }

    fn next_scheduled_request(&mut self) -> Option<RequestEnvelope> {
        let state = &self.state;
        self.queued
            .pop_next(|envelope| classify_envelope(state, envelope))
    }

    fn normal_request_admission_allowed(&self) -> bool {
        self.queued.is_empty()
            || self
                .queued
                .has_ready(|envelope| classify_envelope(&self.state, envelope))
    }

    fn defer_control_during_replay(&mut self, mut control: RequestEnvelope) {
        self.deferred_control_requests = self.requests_rx.len();
        control.replay_delay = ReplayDelay::DeferredControl {
            buffered_requests_eligible: false,
        };
        self.pending.push_back(control);
    }

    // Cleanup already drains the request channels. Materialize the remaining
    // prefix first so the control keeps its position through the drain.
    fn finish_deferred_control_snapshot(&mut self) {
        let remaining = std::mem::take(&mut self.deferred_control_requests);
        if remaining == 0 {
            return;
        }
        let control = self.pending.pop_back().expect("deferred control");
        debug_assert!(matches!(
            control.replay_delay,
            ReplayDelay::DeferredControl { .. }
        ));
        for _ in 0..remaining {
            let Ok(mut envelope) = self.requests_rx.try_recv() else {
                break;
            };
            let stop_batch = is_disconnect_request(&envelope.request);
            envelope.replay_delay = ReplayDelay::Skip;
            self.pending.push_back(envelope);
            if stop_batch {
                break;
            }
        }
        self.pending.push_back(control);
    }

    // Return the number admitted and whether the full chunk was consumed.
    fn try_admit_existing_normal_requests(
        &mut self,
        limit: usize,
        already_eligible: bool,
    ) -> (usize, bool) {
        for admitted in 0..limit {
            if !already_eligible && !self.normal_request_admission_allowed() {
                return (admitted, false);
            }
            let Some(envelope) =
                Self::try_recv_normal_request(&self.requests_rx, self.publish_admission.as_deref())
            else {
                return (admitted, false);
            };
            let stop_batch = is_disconnect_request(&envelope.request);
            self.queued.push_back(envelope);
            if stop_batch {
                return (admitted + 1, false);
            }
        }
        (limit, true)
    }

    fn admit_normal_request_batch(&mut self, first: RequestEnvelope, replay_limit: Option<usize>) {
        let stop_batch = is_disconnect_request(&first.request);
        self.queued.push_back(first);
        if stop_batch {
            return;
        }

        let followups = self.options.max_request_batch.saturating_sub(1);
        let followups = if let Some(replay_limit) = replay_limit {
            // Poll waiting controls before reading fresh publishes.
            let reserved = usize::from(self.deferred_control_requests != 0);
            followups
                .min(self.pending.len() - reserved)
                .min(replay_limit - 1)
        } else if self.normal_request_admission_allowed() {
            followups
        } else {
            return;
        };
        for _ in 0..followups {
            let Some(envelope) = Self::try_next_request(
                &mut self.pending,
                &mut self.pending_wait_started,
                &self.requests_rx,
                self.options.pending_throttle,
                self.publish_admission.as_deref(),
            ) else {
                break;
            };
            let stop_batch = is_disconnect_request(&envelope.request);
            self.queued.push_back(envelope);
            if stop_batch {
                break;
            }
        }
    }

    // Keeping request validation and dispatch together makes the ordering of state updates,
    // persistence, network writes, and completion notices explicit.
    async fn handle_request_internal(
        &mut self,
        envelope: RequestEnvelope,
        should_flush: &mut bool,
        qos0_notices: &mut Vec<PublishNoticeTx>,
        checkpoint_action: &mut SessionCheckpointAction,
    ) -> Result<BatchControl, ConnectionError> {
        if envelope.is_stale_ack() {
            return Ok(BatchControl::Continue);
        }
        if !matches!(envelope.request, Request::Auth(_)) || !self.state.uses_async_authentication()
        {
            return self
                .handle_request_internal_inner(
                    envelope,
                    should_flush,
                    qos0_notices,
                    checkpoint_action,
                )
                .await;
        }
        let mut guard = AuthenticationPollGuard {
            eventloop: self,
            armed: true,
        };
        let result = guard
            .eventloop
            .handle_request_internal_inner(envelope, should_flush, qos0_notices, checkpoint_action)
            .await;
        guard.armed = false;
        result
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_request_internal_inner(
        &mut self,
        envelope: RequestEnvelope,
        should_flush: &mut bool,
        qos0_notices: &mut Vec<PublishNoticeTx>,
        checkpoint_action: &mut SessionCheckpointAction,
    ) -> Result<BatchControl, ConnectionError> {
        #[cfg(not(feature = "ordered-shutdown"))]
        let RequestEnvelope {
            request,
            notice,
            replay,
            ..
        } = envelope;

        #[cfg(feature = "ordered-shutdown")]
        let RequestEnvelope {
            request,
            notice,
            replay,
            meta,
            ..
        } = envelope;

        #[cfg(feature = "ordered-shutdown")]
        if self
            .requests_rx
            .gate()
            .snapshot()
            .0
            .is_some_and(|fence| meta.sequence > fence)
            && !matches!(request, Request::DisconnectNow(_))
        {
            if let Some(notice) = notice {
                Self::discard_shutdown_notice(notice, false, true);
            }
            return Ok(BatchControl::Continue);
        }

        #[cfg(feature = "ordered-shutdown")]
        if !matches!(request, Request::DisconnectNow(_))
            && let Err(error) = self.ensure_ordered_deadline()
        {
            if let Some(completion) = &meta.completion {
                completion.finish(Err(crate::DisconnectNoticeError::DisconnectTimeout));
            }
            if let Some(notice) = notice {
                Self::discard_shutdown_notice(notice, false, false);
            }
            return Err(error);
        }

        #[cfg(feature = "ordered-shutdown")]
        let notice = self.publish_ledger.observe_publish(&request, notice);

        if self.broker_only_session_resume && request_allocates_client_packet_id(&request) {
            if replay {
                self.state.discard_replayed_request(&request);
            }
            reject_broker_only_session_request(&request, notice);
            return Ok(BatchControl::Continue);
        }
        if let Some(unsupported) = self.state.unsupported_broker_capability(&request) {
            if replay {
                self.state.discard_replayed_request(&request);
            }
            reject_unsupported_request(&request, notice, unsupported);
            return Ok(BatchControl::Continue);
        }
        if let Request::Publish(publish) = &request
            && let Some(error) = self.state.outgoing_topic_alias_error(publish)
        {
            if replay {
                self.state.discard_replayed_request(&request);
            }
            if let Some(TrackedNoticeTx::Publish(notice)) = notice {
                notice.error(error);
            }
            return Ok(BatchControl::Continue);
        }

        #[cfg(not(feature = "ordered-shutdown"))]
        match request {
            Request::Disconnect(disconnect) => {
                self.state.fail_auth_exchange_due_to_client_disconnect();
                self.pending_disconnect = Some(PendingDisconnect::new(disconnect, None));
                Ok(BatchControl::Stop)
            }
            Request::DisconnectWithTimeout(disconnect, timeout) => {
                self.state.fail_auth_exchange_due_to_client_disconnect();
                self.pending_disconnect = Some(PendingDisconnect::new(disconnect, Some(timeout)));
                Ok(BatchControl::Stop)
            }
            Request::DisconnectNow(disconnect) => {
                self.state.fail_auth_exchange_due_to_client_disconnect();
                let session_expiry_interval = self.disconnect_session_expiry_interval(&disconnect);
                let session_expiry_override = Self::disconnect_session_expiry_override(&disconnect);
                let (outgoing, _) = self.state.handle_outgoing_packet_with_notice(
                    Request::DisconnectNow(disconnect),
                    notice,
                )?;
                if session_expiry_interval.unwrap_or(0) == 0 || session_expiry_override.is_some() {
                    *checkpoint_action =
                        SessionCheckpointAction::ApplySessionExpiry(session_expiry_interval);
                }
                if let Some(outgoing) = outgoing {
                    if let Err(err) = self
                        .network
                        .as_mut()
                        .expect("connected event loop must have an active network")
                        .write_request(outgoing)
                        .await
                    {
                        return Err(ConnectionError::MqttState(err));
                    }
                    *should_flush = true;
                }
                self.disconnect_complete = true;
                Ok(BatchControl::Stop)
            }
            request => {
                let (outgoing, flush_notice) = if matches!(request, Request::Auth(_))
                    && self.state.uses_async_authentication()
                {
                    self.state
                        .handle_outgoing_packet_with_notice_async(request, notice, replay)
                        .await?
                } else {
                    self.state
                        .handle_outgoing_packet_with_notice_internal(request, notice, replay)?
                };
                if let Some(Packet::Publish(publish)) = &outgoing
                    && let Some(admission) = &self.publish_admission
                {
                    // The state machine is the source of truth for automatic Topic Alias
                    // assignment. Mirror its committed mapping before yielding so strict
                    // producers observe the same ordered state.
                    admission.record_outgoing_topic_alias(publish);
                }
                self.persist_session_or_fail_qos0_notices(qos0_notices, flush_notice)
                    .await?;
                if let Some(outgoing) = outgoing {
                    if let Err(err) = self
                        .network
                        .as_mut()
                        .expect("connected event loop must have an active network")
                        .write_request(outgoing)
                        .await
                    {
                        for notice in qos0_notices.drain(..) {
                            notice.error(PublishNoticeError::Qos0NotFlushed);
                        }
                        return Err(ConnectionError::MqttState(err));
                    }
                    *should_flush = true;
                }
                Ok(BatchControl::Continue)
            }
        }

        #[cfg(feature = "ordered-shutdown")]
        match request {
            Request::DisconnectAfterQueued(disconnect)
            | Request::DisconnectAfterQueuedWithTimeout(disconnect, _) => {
                self.ordered_packet = Some(disconnect.clone());
                self.ordered_completion = meta.completion;
                self.shutdown_phase = crate::ShutdownPhase::Draining;
                self.record_ordered_shutdown("pending");
                self.pending_disconnect = Some(PendingDisconnect {
                    disconnect,
                    deadline: meta.deadline.map(Instant::from_std),
                });
                Ok(BatchControl::Stop)
            }
            Request::Disconnect(disconnect) => {
                if self.requests_rx.gate().has_fence() {
                    self.finish_ordered(Err(crate::DisconnectNoticeError::Superseded));
                }
                self.state.fail_auth_exchange_due_to_client_disconnect();
                self.pending_disconnect = Some(PendingDisconnect::new(disconnect, None));
                Ok(BatchControl::Stop)
            }
            Request::DisconnectWithTimeout(disconnect, timeout) => {
                if self.requests_rx.gate().has_fence() {
                    self.finish_ordered(Err(crate::DisconnectNoticeError::Superseded));
                }
                self.state.fail_auth_exchange_due_to_client_disconnect();
                self.pending_disconnect = Some(PendingDisconnect::new(disconnect, Some(timeout)));
                Ok(BatchControl::Stop)
            }
            Request::DisconnectNow(disconnect) => {
                self.requests_rx.gate().terminate();
                self.state.fail_auth_exchange_due_to_client_disconnect();
                let session_expiry_interval = self.disconnect_session_expiry_interval(&disconnect);
                let session_expiry_override = Self::disconnect_session_expiry_override(&disconnect);
                let (outgoing, _) = self.state.handle_outgoing_packet_with_notice(
                    Request::DisconnectNow(disconnect),
                    notice,
                )?;
                if session_expiry_interval.unwrap_or(0) == 0 || session_expiry_override.is_some() {
                    *checkpoint_action =
                        SessionCheckpointAction::ApplySessionExpiry(session_expiry_interval);
                }
                if let Some(outgoing) = outgoing {
                    if let Err(err) = self
                        .network
                        .as_mut()
                        .expect("connected event loop must have an active network")
                        .write_request(outgoing)
                        .await
                    {
                        return Err(ConnectionError::MqttState(err));
                    }
                    *should_flush = true;
                }
                self.disconnect_complete = true;
                Ok(BatchControl::Stop)
            }
            request => {
                let (outgoing, flush_notice) = if matches!(request, Request::Auth(_))
                    && self.state.uses_async_authentication()
                {
                    self.state
                        .handle_outgoing_packet_with_notice_async(request, notice, replay)
                        .await?
                } else {
                    self.state
                        .handle_outgoing_packet_with_notice_internal(request, notice, replay)?
                };
                if let Some(Packet::Publish(publish)) = &outgoing
                    && let Some(admission) = &self.publish_admission
                {
                    // The state machine is the source of truth for automatic Topic Alias
                    // assignment. Mirror its committed mapping before yielding so strict
                    // producers observe the same ordered state.
                    admission.record_outgoing_topic_alias(publish);
                }
                self.persist_session_or_fail_qos0_notices(qos0_notices, flush_notice)
                    .await?;
                if let Some(outgoing) = outgoing {
                    if let Err(err) = self
                        .network
                        .as_mut()
                        .expect("connected event loop must have an active network")
                        .write_request(outgoing)
                        .await
                    {
                        for notice in qos0_notices.drain(..) {
                            notice.error(PublishNoticeError::Qos0NotFlushed);
                        }
                        return Err(ConnectionError::MqttState(err));
                    }
                    *should_flush = true;
                }
                Ok(BatchControl::Continue)
            }
        }
    }

    async fn flush_request_batch(
        &mut self,
        should_flush: bool,
        qos0_notices: Vec<PublishNoticeTx>,
        checkpoint_action: SessionCheckpointAction,
    ) -> Result<(), ConnectionError> {
        if !should_flush {
            match checkpoint_action {
                SessionCheckpointAction::Save => {}
                SessionCheckpointAction::ApplySessionExpiry(session_expiry_interval) => {
                    self.effective_session_expiry_interval = session_expiry_interval;
                    self.checkpoint_after_connection_loss().await?;
                }
            }
            return Ok(());
        }

        match self
            .flush_network_with_checkpoint_action(checkpoint_action)
            .await
        {
            Ok(()) => {
                for notice in qos0_notices {
                    notice.success(PublishResult::Qos0Flushed);
                }
                Ok(())
            }
            Err(err) => {
                for notice in qos0_notices {
                    notice.error(PublishNoticeError::Qos0NotFlushed);
                }
                Err(err)
            }
        }
    }

    async fn flush_network(&mut self) -> Result<(), ConnectionError> {
        self.network
            .as_mut()
            .expect("connected event loop must have an active network")
            .flush_request()
            .await?;
        Ok(())
    }

    async fn flush_network_with_checkpoint_action(
        &mut self,
        checkpoint_action: SessionCheckpointAction,
    ) -> Result<(), ConnectionError> {
        match checkpoint_action {
            SessionCheckpointAction::Save => self.flush_network().await,
            SessionCheckpointAction::ApplySessionExpiry(session_expiry_interval) => {
                // Preserve current resumable state before exposing a nonzero
                // DISCONNECT override. A zero interval will clear it after flush.
                if session_expiry_interval.unwrap_or(0) == 0 {
                    self.network
                        .as_mut()
                        .expect("connected event loop must have an active network")
                        .flush_request()
                        .await?;
                } else {
                    self.save_persisted_session().await?;
                    self.flush_network().await?;
                }
                self.effective_session_expiry_interval = session_expiry_interval;
                self.checkpoint_after_connection_loss().await
            }
        }
    }

    async fn poll_disconnect_drain(&mut self) -> Result<Option<Event>, ConnectionError> {
        let read_batch_size = self.effective_read_batch_size();
        let read = self
            .network
            .as_mut()
            .expect("disconnect drain requires an active network")
            .read_frame();

        let deadline = self
            .pending_disconnect
            .as_ref()
            .and_then(|pending| pending.deadline);
        let read_deadline = match (deadline, self.keepalive_scan_deadline) {
            (Some(deadline), Some(scan_deadline)) => Some(deadline.min(scan_deadline)),
            (deadline, scan_deadline) => deadline.or(scan_deadline),
        };
        let first = if let Some(read_deadline) = read_deadline {
            select! {
                o = self.immediate_disconnect_rx.recv_async(), if !self.immediate_disconnect_rx.is_disconnected() => match o {
                    Ok(envelope) => return self.handle_immediate_disconnect(envelope).await.map(Some),
                    Err(_) => return Ok(None),
                },
                frame = read => frame,
                () = time::sleep_until(read_deadline) => {
                    return Err(if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        ConnectionError::DisconnectTimeout
                    } else {
                        StateError::AwaitPingResp.into()
                    });
                },
            }
        } else {
            select! {
                o = self.immediate_disconnect_rx.recv_async(), if !self.immediate_disconnect_rx.is_disconnected() => match o {
                    Ok(envelope) => return self.handle_immediate_disconnect(envelope).await.map(Some),
                    Err(_) => return Ok(None),
                },
                frame = read => frame,
            }
        };

        let write_deadline = self.response_write_deadline();
        let write_deadline =
            deadline.map_or(write_deadline, |deadline| deadline.min(write_deadline));
        match self
            .read_network_batch(first, read_batch_size, write_deadline)
            .await
        {
            Ok(()) => Ok(None),
            Err(error) => {
                let error = if deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    && matches!(&error, ConnectionError::MqttState(StateError::Io(source)) if source.kind() == io::ErrorKind::TimedOut)
                {
                    ConnectionError::DisconnectTimeout
                } else {
                    error
                };
                self.defer_connection_error(error).map(Some)
            }
        }
    }

    async fn send_pending_disconnect(&mut self) -> Result<Event, ConnectionError> {
        #[cfg(feature = "ordered-shutdown")]
        self.ensure_ordered_deadline()?;

        #[cfg(feature = "ordered-shutdown")]
        if self.ordered_packet.is_some() {
            self.shutdown_phase = crate::ShutdownPhase::Flushing;
            self.record_ordered_shutdown("pending");
        }

        let disconnect = self
            .pending_disconnect
            .take()
            .expect("pending disconnect checked by caller")
            .disconnect;
        let session_expiry_interval = self.disconnect_session_expiry_interval(&disconnect);
        let session_expiry_override = Self::disconnect_session_expiry_override(&disconnect);
        let clear_persisted_session = session_expiry_interval.unwrap_or(0) == 0;
        let (outgoing, _) = self
            .state
            .handle_outgoing_packet_with_notice(Request::DisconnectNow(disconnect), None)?;

        if let Some(outgoing) = outgoing {
            self.network
                .as_mut()
                .expect("pending disconnect requires an active network")
                .write(outgoing)
                .await?;
            if clear_persisted_session {
                self.network
                    .as_mut()
                    .expect("pending disconnect requires an active network")
                    .flush()
                    .await?;
            } else {
                self.flush_network().await?;
            }

            if clear_persisted_session || session_expiry_override.is_some() {
                self.effective_session_expiry_interval = session_expiry_interval;
            }
        }

        #[cfg(feature = "ordered-shutdown")]
        self.requests_rx.gate().terminate();
        self.drop_unprocessed_requests();
        self.checkpoint_after_connection_loss().await?;
        self.disconnect_complete = true;
        #[cfg(feature = "ordered-shutdown")]
        if self.ordered_packet.is_some() {
            self.ensure_ordered_deadline()?;
            self.finish_ordered(Ok(()));
            self.discard_shutdown_work(false);
            self.shutdown_phase = crate::ShutdownPhase::Completed;
        }

        Ok(self
            .state
            .events
            .pop_front()
            .expect("disconnect transition must queue an event"))
    }

    // Only a successfully flushed PINGREQ advances this deadline. Application
    // traffic must not suppress probes or extend the wait for a PINGRESP.
    fn reset_keepalive_timeout(&mut self) {
        if self.effective_keep_alive.is_zero() {
            self.keepalive_scan_deadline = None;
            return;
        }
        self.keepalive_scan_deadline = None;

        if let Some(timeout) = &mut self.keepalive_timeout {
            timeout
                .as_mut()
                .reset(Instant::now() + self.effective_keep_alive);
        }
    }

    fn apply_connack_keep_alive(&mut self, connack: &ConnAck) {
        self.effective_keep_alive = connack
            .properties
            .as_ref()
            .and_then(|properties| properties.server_keep_alive)
            .map_or(self.options.keep_alive, |keep_alive| {
                Duration::from_secs(u64::from(keep_alive))
            });
    }

    fn pending_request_delay(
        envelope: &RequestEnvelope,
        wait_started: &mut Option<Instant>,
        throttle: Duration,
    ) -> Duration {
        if throttle.is_zero()
            || matches!(
                envelope.replay_delay,
                ReplayDelay::Skip | ReplayDelay::DeferredControl { .. }
            )
        {
            return Duration::ZERO;
        }

        let started = wait_started.get_or_insert_with(Instant::now);
        throttle.saturating_sub(started.elapsed())
    }

    async fn next_pending_request(
        pending: &mut VecDeque<RequestEnvelope>,
        wait_started: &mut Option<Instant>,
        throttle: Duration,
    ) -> Option<RequestEnvelope> {
        let envelope = pending.front()?;
        let remaining = Self::pending_request_delay(envelope, wait_started, throttle);
        if remaining.is_zero() {
            tokio::task::consume_budget().await;
        } else {
            time::sleep(remaining).await;
        }
        // A cancelled poll leaves both the request and its wait start in place.
        *wait_started = None;
        pending.pop_front()
    }

    fn try_next_request(
        pending: &mut VecDeque<RequestEnvelope>,
        wait_started: &mut Option<Instant>,
        rx: &Receiver<RequestEnvelope>,
        pending_throttle: Duration,
        publish_admission: Option<&ManagedPublishAdmission>,
    ) -> Option<RequestEnvelope> {
        if let Some(envelope) = pending.front() {
            if !Self::pending_request_delay(envelope, wait_started, pending_throttle).is_zero()
                || tokio::task::consume_budget().now_or_never().is_none()
            {
                return None;
            }
            *wait_started = None;
            return pending.pop_front();
        }

        Self::try_recv_normal_request(rx, publish_admission)
    }

    fn try_recv_normal_request(
        rx: &Receiver<RequestEnvelope>,
        publish_admission: Option<&ManagedPublishAdmission>,
    ) -> Option<RequestEnvelope> {
        let envelope = rx.try_recv().ok()?;
        if let Some(admission) = publish_admission {
            admission.notify_progress();
        }
        Some(envelope)
    }

    async fn next_request(
        pending: &mut VecDeque<RequestEnvelope>,
        wait_started: &mut Option<Instant>,
        rx: &Receiver<RequestEnvelope>,
        pending_throttle: Duration,
        publish_admission: Option<&ManagedPublishAdmission>,
    ) -> Result<RequestEnvelope, ConnectionError> {
        if let Some(envelope) =
            Self::next_pending_request(pending, wait_started, pending_throttle).await
        {
            return Ok(envelope);
        }

        let receive = rx.recv_async();
        tokio::pin!(receive);
        let mut notify_readiness = rx.capacity() == Some(0);
        let envelope = poll_fn(|cx| {
            let result = receive.as_mut().poll(cx);
            if result.is_pending() && notify_readiness {
                // Polling registers the rendezvous receiver. Managed producers use
                // try_send rather than a channel send waiter, so bridge its readiness
                // once per registration, including after cancellation and rearming.
                notify_readiness = false;
                if let Some(admission) = publish_admission {
                    admission.notify_progress();
                }
            }
            result
        })
        .await
        .map_err(|_| ConnectionError::RequestsDone)?;
        if let Some(admission) = publish_admission {
            admission.notify_progress();
        }
        Ok(envelope)
    }

    fn effective_read_batch_size(&self) -> usize {
        const MAX_READ_BATCH_SIZE: usize = 128;
        const PENDING_FAIRNESS_CAP: usize = 16;

        let configured = self.options.read_batch_size();
        if configured > 0 {
            return configured.clamp(1, MAX_READ_BATCH_SIZE);
        }

        let request_batch = self.options.max_request_batch().max(1);
        let inflight = usize::from(self.state.max_outgoing_inflight);
        let mut adaptive = request_batch.max(inflight / 2).max(8);

        if !self.pending.is_empty()
            || !self.queued.is_empty()
            || !self.requests_rx.is_empty()
            || !self.control_requests_rx.is_empty()
        {
            adaptive = adaptive.min(PENDING_FAIRNESS_CAP);
        }

        adaptive.clamp(1, MAX_READ_BATCH_SIZE)
    }
}

fn classify_envelope(state: &MqttState, envelope: &RequestEnvelope) -> ScheduledRequest {
    if envelope.replay {
        classify_replay_request(state, &envelope.request)
    } else {
        classify_request(state, &envelope.request)
    }
}

fn classify_request(state: &MqttState, request: &Request) -> ScheduledRequest {
    classify_publish_or_control_request(
        request,
        |publish| state.can_send_publish(publish),
        || state.control_packet_identifier_available(),
    )
}

fn classify_replay_request(state: &MqttState, request: &Request) -> ScheduledRequest {
    if let Request::PubRel(pubrel) = request {
        return ScheduledRequest {
            class: RequestClass::Control,
            readiness: if state.can_send_pubrel(pubrel.pkid) {
                RequestReadiness::Ready
            } else {
                RequestReadiness::Blocked
            },
        };
    }
    classify_publish_or_control_request(
        request,
        |publish| state.can_send_replayed_publish(publish),
        || match request {
            Request::Subscribe(subscribe) => state.can_send_replayed_control_packet(subscribe.pkid),
            Request::Unsubscribe(unsubscribe) => {
                state.can_send_replayed_control_packet(unsubscribe.pkid)
            }
            _ => true,
        },
    )
}

fn classify_publish_or_control_request(
    request: &Request,
    can_send_publish: impl FnOnce(&Publish) -> bool,
    can_send_control: impl FnOnce() -> bool,
) -> ScheduledRequest {
    #[cfg(not(feature = "ordered-shutdown"))]
    match request {
        Request::Publish(publish) if publish.qos != crate::mqttbytes::QoS::AtMostOnce => {
            ScheduledRequest {
                class: RequestClass::FlowControlledPublish,
                readiness: if can_send_publish(publish) {
                    RequestReadiness::Ready
                } else {
                    RequestReadiness::Blocked
                },
            }
        }
        Request::Publish(_) => ScheduledRequest {
            class: RequestClass::Publish,
            readiness: RequestReadiness::Ready,
        },
        request if request_needs_fresh_client_packet_id(request) => ScheduledRequest {
            class: RequestClass::Control,
            readiness: if can_send_control() {
                RequestReadiness::Ready
            } else {
                RequestReadiness::Blocked
            },
        },
        _ => ScheduledRequest {
            class: RequestClass::Control,
            readiness: RequestReadiness::Ready,
        },
    }

    #[cfg(feature = "ordered-shutdown")]
    match request {
        Request::DisconnectAfterQueued(_) | Request::DisconnectAfterQueuedWithTimeout(_, _) => {
            ScheduledRequest {
                class: RequestClass::Fence,
                readiness: RequestReadiness::Ready,
            }
        }
        Request::Publish(publish) if publish.qos != crate::mqttbytes::QoS::AtMostOnce => {
            ScheduledRequest {
                class: RequestClass::FlowControlledPublish,
                readiness: if can_send_publish(publish) {
                    RequestReadiness::Ready
                } else {
                    RequestReadiness::Blocked
                },
            }
        }
        Request::Publish(_) => ScheduledRequest {
            class: RequestClass::Publish,
            readiness: RequestReadiness::Ready,
        },
        request if request_needs_fresh_client_packet_id(request) => ScheduledRequest {
            class: RequestClass::Control,
            readiness: if can_send_control() {
                RequestReadiness::Ready
            } else {
                RequestReadiness::Blocked
            },
        },
        _ => ScheduledRequest {
            class: RequestClass::Control,
            readiness: RequestReadiness::Ready,
        },
    }
}

const fn request_needs_fresh_client_packet_id(request: &Request) -> bool {
    matches!(request, Request::Subscribe(_) | Request::Unsubscribe(_))
}

fn request_allocates_client_packet_id(request: &Request) -> bool {
    match request {
        Request::Publish(publish) => publish.qos != crate::mqttbytes::QoS::AtMostOnce,
        request if request_needs_fresh_client_packet_id(request) => true,
        _ => false,
    }
}

fn reject_broker_only_session_request(request: &Request, notice: Option<TrackedNoticeTx>) {
    warn!(
        "rejecting outbound request that needs a client packet identifier after broker-only session resume: {request:?}"
    );

    match notice {
        Some(TrackedNoticeTx::Publish(notice)) => {
            notice.error(PublishNoticeError::BrokerOnlySessionResume);
        }
        Some(TrackedNoticeTx::Subscribe(notice)) => {
            notice.error(SubscribeNoticeError::BrokerOnlySessionResume);
        }
        Some(TrackedNoticeTx::Unsubscribe(notice)) => {
            notice.error(UnsubscribeNoticeError::BrokerOnlySessionResume);
        }
        Some(TrackedNoticeTx::Auth(notice)) => {
            drop(notice);
        }
        Some(TrackedNoticeTx::AckSubmission(_)) | None => {}
    }
}

fn reject_unsupported_request(
    request: &Request,
    notice: Option<TrackedNoticeTx>,
    unsupported: UnsupportedBrokerCapability,
) {
    warn!("rejecting request unsupported by broker capability {unsupported:?}: {request:?}");

    match (unsupported, notice) {
        (UnsupportedBrokerCapability::RetainedPublish, Some(TrackedNoticeTx::Publish(notice))) => {
            notice.error(PublishNoticeError::RetainNotSupported);
        }
        (
            UnsupportedBrokerCapability::PublishQoS { requested, maximum },
            Some(TrackedNoticeTx::Publish(notice)),
        ) => notice.error(PublishNoticeError::QoSNotSupported { requested, maximum }),
        (
            UnsupportedBrokerCapability::SubscriptionIdentifiers,
            Some(TrackedNoticeTx::Subscribe(notice)),
        ) => notice.error(SubscribeNoticeError::SubscriptionIdentifiersNotSupported),
        (
            UnsupportedBrokerCapability::SharedSubscription,
            Some(TrackedNoticeTx::Subscribe(notice)),
        ) => notice.error(SubscribeNoticeError::SharedSubscriptionNotSupported),
        (
            UnsupportedBrokerCapability::WildcardSubscription,
            Some(TrackedNoticeTx::Subscribe(notice)),
        ) => notice.error(SubscribeNoticeError::WildcardSubscriptionNotSupported),
        _ => {}
    }
}

const fn is_disconnect_request(request: &Request) -> bool {
    #[cfg(not(feature = "ordered-shutdown"))]
    {
        matches!(
            request,
            Request::Disconnect(_)
                | Request::DisconnectWithTimeout(_, _)
                | Request::DisconnectNow(_)
        )
    }
    #[cfg(feature = "ordered-shutdown")]
    {
        matches!(
            request,
            Request::Disconnect(_)
                | Request::DisconnectWithTimeout(_, _)
                | Request::DisconnectNow(_)
                | Request::DisconnectAfterQueued(_)
                | Request::DisconnectAfterQueuedWithTimeout(_, _)
        )
    }
}

const fn is_graceful_disconnect_request(request: &Request) -> bool {
    matches!(
        request,
        Request::Disconnect(_) | Request::DisconnectWithTimeout(_, _)
    )
}

/// This stream internally processes requests from the request stream provided to the eventloop
/// while also consuming byte stream from the network and yielding mqtt packets as the output of
/// the stream.
/// This function (for convenience) includes internal delays for users to perform internal sleeps
/// between re-connections so that cancel semantics can be used during this sleep
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectFailurePhase {
    TargetSetup,
    Transport,
    MqttHandshake,
}

impl ConnectFailurePhase {
    #[cfg_attr(not(feature = "tracing"), allow(dead_code))]
    const fn as_str(self) -> &'static str {
        match self {
            Self::TargetSetup => "target_setup",
            Self::Transport => "transport",
            Self::MqttHandshake => "mqtt_handshake",
        }
    }
}

struct ConnectFailure {
    error: ConnectionError,
    phase: ConnectFailurePhase,
}

impl ConnectFailure {
    const fn new(error: ConnectionError, phase: ConnectFailurePhase) -> Self {
        Self { error, phase }
    }
}

async fn connect(
    options: &mut MqttOptions,
    state: &mut MqttState,
    deadline: Instant,
) -> Result<(Network, ConnAck), ConnectFailure> {
    // connect to the broker
    let mut network_options = options.network_options();
    network_options.set_connection_deadline(deadline.into_std());
    let mut network = time::timeout_at(deadline, network_connect(options, network_options))
        .await
        .map_err(|elapsed| {
            ConnectFailure::new(
                ConnectionError::Timeout(elapsed),
                ConnectFailurePhase::Transport,
            )
        })?
        .map_err(|error| {
            let phase = match error {
                ConnectionError::BrokerTransportMismatch => ConnectFailurePhase::TargetSetup,
                #[cfg(feature = "websocket")]
                ConnectionError::InvalidUrl(_) | ConnectionError::RequestModifier(_) => {
                    ConnectFailurePhase::TargetSetup
                }
                _ => ConnectFailurePhase::Transport,
            };
            ConnectFailure::new(error, phase)
        })?;

    // make MQTT connection request (which internally awaits for ack)
    let handshake = time::timeout_at(deadline, mqtt_connect(options, &mut network, state)).await;
    let connack = handshake
        .map_err(|elapsed| {
            state.fail_auth_exchange_due_to_connection_closed();
            ConnectFailure::new(
                ConnectionError::Timeout(elapsed),
                ConnectFailurePhase::MqttHandshake,
            )
        })?
        .map_err(|error| ConnectFailure::new(error, ConnectFailurePhase::MqttHandshake))?;

    Ok((network, connack))
}

#[cfg(feature = "websocket")]
fn websocket_request_context(
    options: &MqttOptions,
    domain: &str,
    port: u16,
    tls_authority: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> crate::WebSocketRequestContext {
    let (dial_host, dial_port) = (domain, port);
    #[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
    let (dial_host, dial_port) = options
        .proxy
        .as_ref()
        .map_or((dial_host, dial_port), |proxy| (proxy.host(), proxy.port()));
    #[cfg(not(any(feature = "http-proxy", feature = "socks-proxy")))]
    let _ = options;

    crate::WebSocketRequestContext {
        broker_host: domain.to_owned(),
        broker_port: port,
        dial_target: socket_address(dial_host, dial_port),
        tls_authority: tls_authority.map(str::to_owned),
        deadline,
    }
}

#[cfg(feature = "websocket")]
async fn prepare_websocket_request(
    options: &MqttOptions,
    domain: &str,
    port: u16,
    tls_authority: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<http::Request<()>, ConnectionError> {
    let mut request = options
        .broker()
        .websocket_url()
        .ok_or(ConnectionError::BrokerTransportMismatch)?
        .into_client_request()?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("mqtt"));

    if let Some(request_modifier) = options.fallible_request_modifier() {
        request.extensions_mut().insert(websocket_request_context(
            options,
            domain,
            port,
            tls_authority,
            deadline,
        ));
        request_modifier(request)
            .await
            .map_err(ConnectionError::RequestModifier)
    } else if let Some(request_modifier) = options.request_modifier() {
        request.extensions_mut().insert(websocket_request_context(
            options,
            domain,
            port,
            tls_authority,
            deadline,
        ));
        Ok(request_modifier(request).await)
    } else {
        Ok(request)
    }
}

#[expect(clippy::too_many_lines)]
async fn network_connect(
    options: &MqttOptions,
    network_options: crate::NetworkOptions,
) -> Result<Network, ConnectionError> {
    let max_incoming_pkt_size = options.max_incoming_packet_size();
    #[cfg(any(feature = "websocket", feature = "custom-tls"))]
    let connection_deadline = network_options.connection_deadline();
    let transport = options.transport();

    // Process Unix files early, as proxy is not supported for them.
    #[cfg(unix)]
    if matches!(&transport, Transport::Unix) {
        let file = options
            .broker()
            .unix_path()
            .ok_or(ConnectionError::BrokerTransportMismatch)?;
        let socket = UnixStream::connect(Path::new(file)).await?;
        let network = Network::new(socket, max_incoming_pkt_size);
        return Ok(network);
    }

    // For websockets domain and port are taken directly from the broker URL.
    let (domain, port) = match &transport {
        #[cfg(feature = "websocket")]
        Transport::Ws => split_url(
            options
                .broker()
                .websocket_url()
                .ok_or(ConnectionError::BrokerTransportMismatch)?,
        )?,
        #[cfg(all(feature = "custom-tls", feature = "websocket"))]
        Transport::Wss(_) => split_url_with_default_port(
            options
                .broker()
                .websocket_url()
                .ok_or(ConnectionError::BrokerTransportMismatch)?,
            Some(443),
        )?,
        _ => options
            .broker()
            .tcp_address()
            .map(|(host, port)| (host.to_owned(), port))
            .ok_or(ConnectionError::BrokerTransportMismatch)?,
    };

    let tcp_stream: Box<dyn AsyncReadWrite> = {
        #[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
        if let Some(proxy) = options.proxy() {
            proxy
                .connect(
                    &domain,
                    port,
                    network_options.clone(),
                    Some(options.effective_socket_connector()),
                )
                .await?
        } else {
            let addr = socket_address(&domain, port);
            options
                .socket_connect(addr, network_options.clone())
                .await?
        }
        #[cfg(not(any(feature = "http-proxy", feature = "socks-proxy")))]
        {
            let addr = socket_address(&domain, port);
            options
                .socket_connect(addr, network_options.clone())
                .await?
        }
    };

    let network = match transport {
        Transport::Tcp => Network::new(tcp_stream, max_incoming_pkt_size),
        #[cfg(feature = "custom-tls")]
        Transport::Tls(tls_config) => {
            let socket = tls::tls_connect_with_deadline(
                &domain,
                port,
                &tls_config,
                tcp_stream,
                connection_deadline,
            )
            .await?;
            Network::new(socket, max_incoming_pkt_size)
        }
        #[cfg(unix)]
        Transport::Unix => unreachable!(),
        #[cfg(feature = "websocket")]
        Transport::Ws => {
            let request =
                prepare_websocket_request(options, &domain, port, None, connection_deadline)
                    .await?;

            let (socket, response) =
                async_tungstenite::tokio::client_async(request, tcp_stream).await?;
            validate_response_headers(&response)?;

            Network::new(WsAdapter::new(socket), max_incoming_pkt_size)
        }
        #[cfg(all(feature = "custom-tls", feature = "websocket"))]
        Transport::Wss(tls_config) => {
            let request = prepare_websocket_request(
                options,
                &domain,
                port,
                Some(&domain),
                connection_deadline,
            )
            .await?;

            let tls_stream = tls::tls_connect_with_deadline(
                &domain,
                port,
                &tls_config,
                tcp_stream,
                connection_deadline,
            )
            .await?;
            let (socket, response) =
                async_tungstenite::tokio::client_async(request, tls_stream).await?;
            validate_response_headers(&response)?;

            Network::new(WsAdapter::new(socket), max_incoming_pkt_size)
        }
    };

    Ok(network)
}

async fn mqtt_connect(
    options: &mut MqttOptions,
    network: &mut Network,
    state: &mut MqttState,
) -> Result<ConnAck, ConnectionError> {
    state.refresh_auth_client_id(&options.client_id);
    state.connection_failure_packet.clear();
    network.set_max_outgoing_size(None);
    network.set_validate_incoming_publish_payload(options.validate_incoming_publish_payload());
    state.set_client_topic_alias_max(options.topic_alias_max());
    state.set_client_receive_maximum(options.receive_maximum());
    let authentication_method = options.authentication_method();
    let auth_exchange_started = authentication_method.is_some();
    let start_auth_properties = state
        .begin_authentication_connect_async(authentication_method)
        .await?;
    let mut connect_properties = options.connect_properties();
    if let Some(auth_properties) = start_auth_properties {
        let properties = connect_properties.get_or_insert_with(ConnectProperties::new);
        properties.authentication_method = auth_properties.method;
        properties.authentication_data = auth_properties.data;
        properties
            .user_properties
            .extend(auth_properties.user_properties);
    }

    let result = mqtt_connect_inner(options, network, state, connect_properties).await;
    if result.is_err() && auth_exchange_started {
        if matches!(&result, Err(ConnectionError::Redirect(_))) {
            state.fail_auth_exchange_due_to_redirect();
        } else if let Err(ConnectionError::ConnectionRefused(reason)) = &result {
            state.fail_auth_exchange_due_to_broker_rejection(*reason);
        } else {
            state.fail_auth_exchange_due_to_connection_closed();
        }
    }
    result
}

#[allow(clippy::too_many_lines)]
async fn mqtt_connect_inner(
    options: &mut MqttOptions,
    network: &mut Network,
    state: &mut MqttState,
    connect_properties: Option<ConnectProperties>,
) -> Result<ConnAck, ConnectionError> {
    let sent_client_id = options.client_id();

    // send mqtt connect packet
    network
        .write(Packet::Connect(
            Connect {
                client_id: sent_client_id.clone(),
                keep_alive: u16::try_from(options.keep_alive().as_secs()).unwrap_or(u16::MAX),
                clean_start: options.clean_start(),
                properties: connect_properties,
            },
            options.last_will(),
            options.auth().clone(),
        ))
        .await?;
    network.flush().await?;

    // validate connack
    loop {
        let incoming = network.read().await.map_err(|error| {
            // Framing already sent the protocol DISCONNECT. A rejected AUTH
            // still has a reason code, so apply the same pre-CONNACK rule.
            if let Some(reason) = error.auth_protocol_error_reason()
                && *reason != super::AuthReasonCode::Continue
            {
                state.fail_auth_exchange_due_to_protocol_error();
                return ConnectionError::AuthProcessingError;
            }
            state.handle_auth_decode_error(error).into()
        })?;
        match incoming {
            Incoming::ConnAck(connack) => {
                if connack.code != ConnectReturnCode::Success {
                    state
                        .connection_failure_packet
                        .retain(Packet::ConnAck(connack.clone()));
                }
                if let Err(err) = validate_connack_session_present_for_reason_code(&connack) {
                    send_protocol_error_disconnect(network).await;
                    return Err(err.into());
                }

                if let Err(err) = validate_connack_response_information(options, &connack) {
                    if connack.code == ConnectReturnCode::Success {
                        send_protocol_error_disconnect(network).await;
                    }
                    return Err(err.into());
                }

                if connack.code != ConnectReturnCode::Success {
                    let redirect_reason = match connack.code {
                        ConnectReturnCode::UseAnotherServer => {
                            Some(RedirectReason::UseAnotherServer)
                        }
                        ConnectReturnCode::ServerMoved => Some(RedirectReason::ServerMoved),
                        _ => None,
                    };
                    if let Some(reason) = redirect_reason {
                        return Err(ConnectionError::Redirect(RedirectError {
                            outcome: RedirectOutcome {
                                reason,
                                server_reference: connack
                                    .properties
                                    .as_ref()
                                    .and_then(|properties| properties.server_reference.clone()),
                                source: RedirectSource::ConnAck,
                            },
                            failure: RedirectFailure::Disabled,
                        }));
                    }
                    return Err(ConnectionError::ConnectionRefused(connack.code));
                }

                if let Err(err) = state.validate_successful_connack_authentication_method(&connack)
                {
                    send_protocol_error_disconnect(network).await;
                    return Err(err.into());
                }

                if let Some(props) = &connack.properties {
                    match (&props.assigned_client_identifier, sent_client_id.is_empty()) {
                        (Some(assigned_client_identifier), true)
                            if !assigned_client_identifier.is_empty() =>
                        {
                            options.set_client_id(assigned_client_identifier.clone());
                            state.refresh_auth_client_id(&options.client_id);
                        }
                        (Some(_) | None, true) | (Some(_), false) => {
                            send_protocol_error_disconnect(network).await;
                            return Err(StateError::Deserialization(
                                super::mqttbytes::Error::ProtocolError,
                            )
                            .into());
                        }
                        (None, false) => {}
                    }

                    network.set_max_outgoing_size(props.max_packet_size);
                } else if sent_client_id.is_empty() {
                    send_protocol_error_disconnect(network).await;
                    return Err(StateError::Deserialization(
                        super::mqttbytes::Error::ProtocolError,
                    )
                    .into());
                }
                return Ok(connack);
            }
            // Only Continue is valid before CONNACK. Keep the authentication-specific
            // connection error while notifying the authenticator and the broker.
            Incoming::Auth(auth) if auth.code != super::AuthReasonCode::Continue => {
                state.fail_auth_exchange_due_to_protocol_error();
                send_protocol_error_disconnect(network).await;
                return Err(ConnectionError::AuthProcessingError);
            }
            Incoming::Auth(auth) => match state
                .handle_incoming_packet_with_effects_async(Incoming::Auth(auth))
                .await
                .map(super::state::IncomingPacketEffects::complete_notices)
            {
                Ok(Some(outgoing)) => {
                    network.write(outgoing).await?;
                    network.flush().await?;
                }
                Ok(None) => {}
                Err(err @ StateError::Deserialization(super::mqttbytes::Error::ProtocolError)) => {
                    send_protocol_error_disconnect(network).await;
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            },
            packet => return Err(ConnectionError::NotConnAck(Box::new(packet))),
        }
    }
}

fn validate_connack_response_information(
    options: &MqttOptions,
    connack: &ConnAck,
) -> Result<(), StateError> {
    // [MQTT-3.1.2-28] If Request Response Information was 0 (or absent, which
    // defaults to 0), the Server MUST NOT return Response Information in the
    // CONNACK.
    let request_response_info = options.request_response_info().unwrap_or(0);
    if request_response_info == 0
        && let Some(props) = &connack.properties
        && props.response_information.is_some()
    {
        return Err(StateError::Deserialization(
            super::mqttbytes::Error::ProtocolError,
        ));
    }

    Ok(())
}

fn validate_connack_session_present_for_reason_code(connack: &ConnAck) -> Result<(), StateError> {
    if connack.code != ConnectReturnCode::Success && connack.session_present {
        return Err(StateError::Deserialization(
            super::mqttbytes::Error::ProtocolError,
        ));
    }

    Ok(())
}

async fn send_protocol_error_disconnect(network: &mut Network) {
    let write_succeeded = network
        .write(Packet::Disconnect(Disconnect::new(
            DisconnectReasonCode::ProtocolError,
        )))
        .await
        .is_ok();
    if write_succeeded && let Err(error) = network.flush().await {
        warn!("ignoring protocol error disconnect flush failure: {error:?}");
    }
}

const fn should_replay_after_reconnect(request: &Request) -> bool {
    !matches!(request, Request::PubAck(_) | Request::PubRec(_))
}

#[cfg(test)]
#[path = "eventloop_response_tests.rs"]
mod response_write_tests;

#[cfg(test)]
mod tests {
    #[tokio::test(start_paused = true)]
    async fn unthrottled_replay_reserves_the_waiting_disconnect() {
        let mut options = MqttOptions::new("unthrottled-disconnect", "localhost");
        options.set_keep_alive(0).set_max_request_batch(1);
        let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(4).build();
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))));
        let (socket, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, Some(1024)));
        client
            .try_disconnect_with(crate::DisconnectOptions::graceful_with_timeout(
                Duration::from_secs(1),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.select().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(0))
        ));
        client
            .try_publish(
                "later",
                vec![1],
                crate::PublishOptions::new(QoS::AtLeastOnce),
            )
            .unwrap();
        assert!(matches!(
            time::timeout(Duration::from_secs(2), eventloop.select())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::Disconnect)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn throttled_control_snapshot_admits_only_one_chunk_before_polling_network() {
        const BUFFERED: usize = 2 * MAX_REPLAY_ADMISSIONS_PER_TURN;
        let mut options = MqttOptions::new("snapshot-budget", "localhost");
        options
            .set_keep_alive(0)
            .set_pending_throttle(Duration::from_secs(5))
            .set_max_request_batch(BUFFERED);
        let (client, mut eventloop) = crate::AsyncClient::builder(options)
            .capacity(BUFFERED)
            .build();
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))));
        let (socket, mut peer) = tokio::io::duplex(32 * 1024);
        eventloop.network = Some(Network::new(socket, Some(1024)));
        for _ in 0..BUFFERED {
            client
                .try_publish(
                    "earlier",
                    vec![1],
                    crate::PublishOptions::new(QoS::AtMostOnce),
                )
                .unwrap();
        }
        client
            .try_disconnect_with(crate::DisconnectOptions::graceful())
            .unwrap();

        assert!(
            time::timeout(Duration::from_secs(1), eventloop.select())
                .await
                .is_err()
        );
        assert_eq!(eventloop.requests_rx.len(), BUFFERED);
        client
            .try_publish(
                "later",
                vec![2],
                crate::PublishOptions::new(QoS::AtLeastOnce),
            )
            .unwrap_err();
        assert!(matches!(
            eventloop.select().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(0))
        ));

        tokio::task::unconstrained(async {
            {
                let mut select = std::pin::pin!(eventloop.select());
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(select.as_mut().poll(&mut context).is_pending());
            }
            assert_eq!(
                eventloop.requests_rx.len(),
                BUFFERED - MAX_REPLAY_ADMISSIONS_PER_TURN
            );
            client
                .try_publish(
                    "later",
                    vec![2],
                    crate::PublishOptions::new(QoS::AtLeastOnce),
                )
                .unwrap();
            peer.write_all(&[0xd0, 0]).await.unwrap();
            for _ in 0..MAX_REPLAY_ADMISSIONS_PER_TURN {
                assert!(matches!(
                    eventloop.select().await.unwrap(),
                    Event::Outgoing(Outgoing::Publish(0))
                ));
            }
            assert!(matches!(
                eventloop.select().await.unwrap(),
                Event::Incoming(Packet::PingResp)
            ));
            assert_eq!(
                eventloop.requests_rx.len(),
                BUFFERED - MAX_REPLAY_ADMISSIONS_PER_TURN + 1
            );

            for _ in 0..(BUFFERED - MAX_REPLAY_ADMISSIONS_PER_TURN) {
                assert!(matches!(
                    eventloop.select().await.unwrap(),
                    Event::Outgoing(Outgoing::Publish(0))
                ));
            }
            assert!(matches!(
                eventloop.select().await.unwrap(),
                Event::Outgoing(Outgoing::Disconnect)
            ));
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_disconnect_preserves_eligible_publishes_when_replay_fills_the_window() {
        for delay in [Duration::ZERO, Duration::from_millis(50)] {
            let mut options = MqttOptions::new("graceful-replay-window", "localhost");
            options
                .set_outgoing_inflight_upper_limit(1)
                .set_keep_alive(0)
                .set_max_request_batch(1)
                .set_pending_throttle(delay);
            let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(4).build();
            for _ in 0..2 {
                client
                    .try_publish(
                        "replay",
                        vec![1],
                        crate::PublishOptions::new(QoS::AtLeastOnce),
                    )
                    .unwrap();
            }
            eventloop.clean();
            let (socket, mut broker) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(socket, Some(1024)));
            client
                .try_publish(
                    "earlier",
                    vec![2],
                    crate::PublishOptions::new(QoS::AtMostOnce),
                )
                .unwrap();
            client
                .try_disconnect_with(crate::DisconnectOptions::graceful_with_timeout(
                    Duration::from_secs(1),
                ))
                .unwrap();

            assert!(matches!(
                eventloop.select().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(1))
            ));
            client
                .try_publish(
                    "later",
                    vec![3],
                    crate::PublishOptions::new(QoS::AtLeastOnce),
                )
                .unwrap();
            assert!(
                time::timeout(Duration::from_millis(100), eventloop.select())
                    .await
                    .is_err()
            );
            broker.write_all(&[0x40, 0x02, 0, 1]).await.unwrap();

            let mut sent = vec![1];
            time::timeout(Duration::from_secs(2), async {
                loop {
                    match eventloop.select().await.unwrap() {
                        Event::Outgoing(Outgoing::Publish(pkid)) => {
                            sent.push(pkid);
                            if pkid != 0 {
                                let [high, low] = pkid.to_be_bytes();
                                broker.write_all(&[0x40, 0x02, high, low]).await.unwrap();
                            }
                        }
                        Event::Incoming(Packet::PubAck(_)) => {}
                        Event::Outgoing(Outgoing::Disconnect) => break,
                        event => panic!("unexpected event: {event:?}"),
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(sent, [1, 2, 0], "throttle {delay:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_disconnect_preserves_its_publish_snapshot_during_replay() {
        for (buffered_before_disconnect, batch_size) in [(false, 1), (true, 4)] {
            let mut options = MqttOptions::new("graceful-replay", "localhost");
            options
                .set_keep_alive(0)
                .set_pending_throttle(Duration::from_secs(5))
                .set_max_request_batch(batch_size);
            let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(4).build();
            let qos0 = crate::PublishOptions::new(QoS::AtMostOnce);
            client
                .publish("replay", vec![1], qos0.clone())
                .await
                .unwrap();
            eventloop.clean();
            let (socket, _peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(socket, Some(1024)));
            if buffered_before_disconnect {
                client.publish("earlier", vec![2], qos0).await.unwrap();
            }
            client
                .disconnect_with(crate::DisconnectOptions::graceful_with_timeout(
                    Duration::from_secs(1),
                ))
                .await
                .unwrap();

            // Let the event loop pick up the disconnect and then cancel the poll
            // while the older replay request is still throttled.
            assert!(
                time::timeout(Duration::from_secs(1), eventloop.select())
                    .await
                    .is_err()
            );
            client
                .publish(
                    "later",
                    vec![3],
                    crate::PublishOptions::new(QoS::AtLeastOnce),
                )
                .await
                .unwrap();

            let first = time::timeout(Duration::from_secs(5), eventloop.select())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(first, Event::Outgoing(Outgoing::Publish(0))));
            if buffered_before_disconnect {
                let earlier = time::timeout(Duration::from_secs(1), eventloop.select())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(earlier, Event::Outgoing(Outgoing::Publish(0))));
            }
            let disconnect = time::timeout(Duration::from_secs(2), eventloop.select())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(disconnect, Event::Outgoing(Outgoing::Disconnect)));
        }
    }

    #[test]
    fn cleanup_repairs_topic_aliases_in_the_deferred_control_snapshot() {
        let options = MqttOptions::new("replay-alias-snapshot", "localhost");
        let (mut eventloop, requests, _controls, _immediate) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(4),
            );
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))));
        for topic in ["captured/topic", ""] {
            requests
                .try_send(RequestEnvelope::plain(Request::Publish(
                    publish_with_alias(topic, QoS::AtMostOnce, 1),
                )))
                .unwrap();
        }
        eventloop.defer_control_during_replay(RequestEnvelope::plain(Request::PubAck(
            PubAck::new(1, None),
        )));
        assert_eq!(eventloop.requests_rx.len(), 2);

        eventloop.clean();

        assert_eq!(eventloop.pending.len(), 3);
        for envelope in eventloop.pending.iter().skip(1) {
            let Request::Publish(publish) = &envelope.request else {
                panic!("expected a captured publish");
            };
            assert_eq!(publish.topic.as_ref(), b"captured/topic");
            assert_eq!(
                publish
                    .properties
                    .as_ref()
                    .and_then(|props| props.topic_alias),
                None
            );
        }
    }

    #[test]
    fn replay_yields_and_polls_network_outside_a_tokio_task() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let backlog = 2 * MAX_REPLAY_ADMISSIONS_PER_TURN;
        for batch_size in [1, backlog] {
            let mut options = MqttOptions::new("external-replay-poll", "localhost");
            options
                .set_outgoing_inflight_upper_limit(1)
                .set_keep_alive(0)
                .set_max_request_batch(batch_size);
            let (mut eventloop, _sender) = EventLoop::new_for_async_client(options, 1);
            let (socket, mut peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(socket, Some(1024)));
            eventloop
                .state
                .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
                .unwrap();
            eventloop.state.events.clear();
            eventloop.pending.extend(
                (0..backlog)
                    .map(|_| RequestEnvelope::plain(Request::Publish(publish(QoS::AtLeastOnce)))),
            );

            let event = {
                let mut select = std::pin::pin!(eventloop.select());
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(select.as_mut().poll(&mut context).is_pending());
                peer.write_all(&[0x40, 0x02, 0x00, 0x01])
                    .now_or_never()
                    .unwrap()
                    .unwrap();
                select
                    .as_mut()
                    .now_or_never()
                    .expect("the socket should be polled before admitting another replay batch")
                    .unwrap()
            };
            assert!(matches!(event, Event::Incoming(Packet::PubAck(ack)) if ack.pkid == 1));
            assert_eq!(
                eventloop.pending.len(),
                backlog - MAX_REPLAY_ADMISSIONS_PER_TURN
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admits_subscribe_during_throttled_replay_on_zero_capacity_channel() {
        for (use_try, batch_size) in [(true, 1), (false, 4)] {
            let mut options = MqttOptions::new("replay-control-admission", "localhost");
            options
                .set_keep_alive(0)
                .set_pending_throttle(Duration::from_secs(5))
                .set_max_request_batch(batch_size);
            let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(0).build();
            for _ in 0..2 {
                eventloop
                    .state
                    .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
                    .unwrap();
            }
            eventloop.clean();
            eventloop.state.events.clear();
            let (socket, _peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(socket, Some(1024)));

            let (first_event, ()) = tokio::join!(
                biased;
                eventloop.select(),
                async {
                    if use_try {
                        client.try_subscribe("control", QoS::AtMostOnce).unwrap();
                    } else {
                        time::timeout(
                            Duration::from_secs(1),
                            client.subscribe("control", QoS::AtMostOnce),
                        )
                        .await
                        .expect("subscribe should be admitted during the replay delay")
                        .unwrap();
                    }
                }
            );
            assert!(matches!(
                first_event.unwrap(),
                Event::Outgoing(Outgoing::Publish(1))
            ));
            assert!(matches!(
                eventloop.select().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(2))
            ));
            let control = time::timeout(Duration::from_secs(1), eventloop.select())
                .await
                .expect("a fresh control should have no replay delay of its own")
                .unwrap();
            assert!(matches!(control, Event::Outgoing(Outgoing::Subscribe(_))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_publish_batch_lets_subscribe_bypass_blocked_replay() {
        let mut options = MqttOptions::new("replay-control", "localhost");
        options
            .set_outgoing_inflight_upper_limit(1)
            .set_keep_alive(0)
            .set_max_request_batch(4);
        let (mut eventloop, requests, controls, _immediate) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(4),
            );
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();
        eventloop.state.events.clear();
        for _ in 0..2 {
            eventloop
                .pending
                .push_back(RequestEnvelope::plain(Request::Publish(publish(
                    QoS::AtLeastOnce,
                ))));
        }
        requests
            .try_send(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))))
            .unwrap();
        controls
            .try_send(RequestEnvelope::plain(Request::Subscribe(subscribe())))
            .unwrap();

        let event = time::timeout(Duration::from_secs(1), eventloop.select())
            .await
            .expect("SUBSCRIBE should be sent without a PUBACK")
            .unwrap();
        assert!(matches!(event, Event::Outgoing(Outgoing::Subscribe(_))));
        assert_eq!(eventloop.requests_rx.len(), 1);
    }

    #[tokio::test]
    async fn blocked_replay_yields_even_when_admitting_a_large_batch() {
        let mut options = MqttOptions::new("replay-budget", "localhost");
        options
            .set_outgoing_inflight_upper_limit(1)
            .set_keep_alive(0)
            .set_max_request_batch(4096);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, Some(1024)));
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();
        eventloop.state.events.clear();
        for _ in 0..2048 {
            eventloop
                .pending
                .push_back(RequestEnvelope::plain(Request::Publish(publish(
                    QoS::AtLeastOnce,
                ))));
        }
        tokio::spawn(async move {
            {
                let mut poll = std::pin::pin!(eventloop.select());
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(poll.as_mut().poll(&mut context).is_pending());
            }
            assert!(!eventloop.pending.is_empty());
            assert!(!eventloop.queued.is_empty());
            assert_eq!(eventloop.state.inflight(), 1);

            // The peer can release the window while replay still has work left.
            peer.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap();
            assert!(matches!(eventloop.select().await.unwrap(),
                Event::Incoming(Packet::PubAck(ack)) if ack.pkid == 1));
        })
        .await
        .unwrap();
    }

    use super::*;
    use crate::framed::ReadBatch;
    use crate::mqttbytes::{Error as MqttError, QoS};
    use crate::notice::DeferredNotice;
    use crate::session::PersistedSession;
    use crate::{AckMode, BrokerSessionResumePolicy, TopicAliasPolicy};
    use crate::{Auth, AuthProperties, AuthReasonCode};
    use crate::{
        ConnAckProperties, PubAck, PubComp, PubCompReason, PubRec, PubRel, PublishProperties,
        SubAck, SubscribeFilter, SubscribeProperties, SubscribeReasonCode, UnsubAck,
        UnsubAckReason,
    };
    use bytes::{Bytes, BytesMut};
    #[cfg(not(feature = "ordered-shutdown"))]
    use flume::TryRecvError;

    #[cfg(feature = "ordered-shutdown")]
    use rumqttc_core::admission::TryRecvError;

    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
    use tokio::sync::Notify;

    #[cfg(feature = "ordered-shutdown")]
    #[tokio::test]
    async fn ordered_deadline_preserves_events_from_a_failed_keepalive_scan() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut options = MqttOptions::new("ping-response", "localhost");
        options.set_keep_alive(1);
        let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(1).build();
        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, None));
        eventloop.handle_keepalive_ping().await.unwrap();
        peer.read_exact(&mut [0; 2]).await.unwrap();
        let mut packet = [0x32, 6, 0, 1, b'a', 0, 7, 0];
        for pkid in [7, 8] {
            packet[6] = pkid;
            peer.write_all(&packet).await.unwrap();
        }
        assert!(
            matches!(eventloop.handle_keepalive_ping().await.unwrap(), Event::Incoming(Packet::Publish(publish)) if publish.pkid == 7)
        );
        peer.read_exact(&mut [0; 8]).await.unwrap();
        let notice = client
            .try_disconnect_after_queued_with_timeout(Duration::ZERO)
            .unwrap();

        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert!(
            matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::Publish(publish)) if publish.pkid == 8)
        );
        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubAck(8))
        );
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::OrderedDisconnect(
                crate::DisconnectNoticeError::DisconnectTimeout
            ))
        ));
        assert!(matches!(
            notice.wait_async().await,
            Err(crate::DisconnectNoticeError::DisconnectTimeout)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_deadline_bounds_a_started_response_write() {
        use tokio::io::AsyncWriteExt;

        let mut options = MqttOptions::new("disconnect-backpressure", "localhost");
        options.set_keep_alive(0);
        let mut eventloop = EventLoop::new(options, 1);
        let (socket, mut peer) = tokio::io::duplex(8);
        let mut network = Network::new(socket, None);
        for _ in 0..4 {
            network.write(Packet::PingReq).await.unwrap();
            network.flush().await.unwrap();
        }
        network.write(Packet::PingReq).await.unwrap();
        network.set_backpressure_boundary(1);
        eventloop.network = Some(network);
        peer.write_all(&[0x32, 6, 0, 1, b'a', 0, 7, 0])
            .await
            .unwrap();
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            Some(Duration::from_secs(1)),
        ));

        let result = time::timeout(Duration::from_secs(2), eventloop.poll_disconnect_drain())
            .await
            .expect("graceful disconnect must retain its response-write deadline");
        assert!(matches!(
            result,
            Ok(Some(Event::Incoming(Packet::Publish(_))))
        ));
        assert!(eventloop.network.is_none());
        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::DisconnectTimeout)
        ));
    }

    async fn assert_response_survives_arbitration_under_backpressure(
        qos2: bool,
        ready_timer: bool,
    ) {
        use futures_util::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for _ in 0..100 {
            let mut options = MqttOptions::new("read-cancellation", "localhost");
            options
                .set_keep_alive(u16::from(ready_timer))
                .set_max_request_batch(1)
                .set_read_batch_size(1);
            let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
            if ready_timer {
                eventloop.keepalive_timeout = Some(Box::pin(time::sleep(Duration::from_secs(1))));
                time::advance(Duration::from_secs(1)).await;
            }
            let mut completion = None;
            let (incoming, pkid) = if qos2 {
                let (tx, notice) = PublishNoticeTx::new();
                let (packet, _) = eventloop
                    .state
                    .handle_outgoing_packet_with_notice(
                        Request::Publish(Publish::new("s", QoS::ExactlyOnce, Vec::new(), None)),
                        Some(TrackedNoticeTx::Publish(tx)),
                    )
                    .unwrap();
                let Some(Packet::Publish(publish)) = packet else {
                    panic!("expected outgoing publish")
                };
                completion = Some(notice);
                eventloop.state.events.clear();
                let [hi, lo] = publish.pkid.to_be_bytes();
                (vec![0x50, 2, hi, lo], publish.pkid)
            } else {
                ([0x32, 6, 0, 1, b'a', 0, 7, 0].to_vec(), 7)
            };
            let (socket, mut peer) = tokio::io::duplex(8);
            let mut network = Network::new(socket, None);
            // Fill the transport, then leave a frame buffered. Sending either
            // the request or the reply must wait for the peer to read first.
            for _ in 0..4 {
                network.write(Packet::PingReq).await.unwrap();
                network.flush().await.unwrap();
            }
            network.write(Packet::PingReq).await.unwrap();
            network.set_backpressure_boundary(1);
            eventloop.network = Some(network);
            peer.write_all(&incoming).await.unwrap();
            if !ready_timer {
                request_tx
                    .try_send(RequestEnvelope::plain(Request::Publish(Publish::new(
                        "q",
                        QoS::AtMostOnce,
                        Vec::new(),
                        None,
                    ))))
                    .unwrap();
            }

            let first = {
                let polling = eventloop.select();
                tokio::pin!(polling);
                // Keep the future alive. A ready application event here means
                // arbitration cancelled a started batch and lost its reply.
                assert!(
                    polling.as_mut().now_or_never().is_none(),
                    "event returned before its response could be written"
                );
                let mut buffered = [0; 8];
                peer.read_exact(&mut buffered).await.unwrap();
                assert_eq!(buffered, [0xc0, 0, 0xc0, 0, 0xc0, 0, 0xc0, 0]);
                polling.await.unwrap()
            };
            assert_eq!(read_packet_bytes(&mut peer).await, [0xc0, 0]);
            let competing_event = Event::Outgoing(if ready_timer {
                Outgoing::PingReq
            } else {
                Outgoing::Publish(0)
            });
            let competing_header = if ready_timer { 0xc0 } else { 0x30 };
            let incoming_event = if first == competing_event {
                assert_eq!(read_packet_bytes(&mut peer).await[0], competing_header);
                eventloop.select().await.unwrap()
            } else {
                first
            };
            if qos2 {
                assert!(
                    matches!(incoming_event, Event::Incoming(Packet::PubRec(packet)) if packet.pkid == pkid)
                );
            } else {
                assert!(
                    matches!(incoming_event, Event::Incoming(Packet::Publish(packet)) if packet.pkid == pkid)
                );
            }
            let [hi, lo] = pkid.to_be_bytes();
            assert_eq!(
                read_packet_bytes(&mut peer).await,
                [if qos2 { 0x62 } else { 0x40 }, 2, hi, lo]
            );
            assert_eq!(
                eventloop.select().await.unwrap(),
                Event::Outgoing(if qos2 {
                    Outgoing::PubRel(pkid)
                } else {
                    Outgoing::PubAck(pkid)
                })
            );
            if let Some(completion) = completion {
                peer.write_all(&[0x70, 2, hi, lo]).await.unwrap();
                loop {
                    match eventloop.select().await.unwrap() {
                        Event::Incoming(Packet::PubComp(packet)) => {
                            assert_eq!(packet.pkid, pkid);
                            break;
                        }
                        event if event == competing_event => {
                            assert_eq!(read_packet_bytes(&mut peer).await[0], competing_header);
                        }
                        other => panic!("unexpected event: {other:?}"),
                    }
                }
                let result = time::timeout(Duration::from_secs(1), completion.wait_async())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(result, PublishResult::Qos2Completed(_)));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ready_request_cannot_cancel_a_puback_under_backpressure() {
        assert_response_survives_arbitration_under_backpressure(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn ready_request_cannot_cancel_a_pubrel_under_backpressure() {
        assert_response_survives_arbitration_under_backpressure(true, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn ready_timer_cannot_cancel_a_puback_under_backpressure() {
        assert_response_survives_arbitration_under_backpressure(false, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn ready_timer_cannot_cancel_a_pubrel_under_backpressure() {
        assert_response_survives_arbitration_under_backpressure(true, true).await;
    }

    #[tokio::test]
    async fn keepalive_handler_delivers_scanned_publishes_before_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for close_peer in [false, true] {
            let mut options = MqttOptions::new("ping-response", "localhost");
            options.set_keep_alive(1).set_read_batch_size(1);
            let mut eventloop = EventLoop::new(options, 1);
            let (socket, mut peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(socket, None));
            eventloop.handle_keepalive_ping().await.unwrap();
            peer.read_exact(&mut [0; 2]).await.unwrap();
            for pkid in 1..=3 {
                let mut packet = [0x32, 6, 0, 1, b'a', 0, 7, 0].to_vec();
                packet[6] = pkid;
                peer.write_all(&packet).await.unwrap();
            }
            if close_peer {
                peer.shutdown().await.unwrap();
            }

            let first = eventloop.handle_keepalive_ping().await.unwrap();
            assert!(
                matches!(first, Event::Incoming(Packet::Publish(publish)) if publish.pkid == 1)
            );
            assert!(eventloop.network.is_some());
            // All three publishes have already been acknowledged on the wire.
            let mut acks = [0; 12];
            peer.read_exact(&mut acks).await.unwrap();
            assert_eq!(acks, [0x40, 2, 0, 1, 0x40, 2, 0, 2, 0x40, 2, 0, 3]);
            if !close_peer {
                // This late response must not restart scanning or cancel the
                // latched failure while we deliver the committed events.
                peer.write_all(&[0xd0, 0]).await.unwrap();
            }
            for pkid in 1..=3 {
                if pkid != 1 {
                    assert!(
                        matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::Publish(publish)) if publish.pkid == pkid)
                    );
                }
                assert_eq!(
                    eventloop.poll().await.unwrap(),
                    Event::Outgoing(Outgoing::PubAck(pkid))
                );
                assert!(eventloop.network.is_some());
            }
            let error = eventloop.poll().await.unwrap_err();
            if close_peer {
                assert!(matches!(
                    error,
                    ConnectionError::MqttState(StateError::ConnectionAborted)
                ));
            } else {
                assert!(matches!(
                    error,
                    ConnectionError::MqttState(StateError::AwaitPingResp)
                ));
            }
            assert!(eventloop.network.is_none());
            assert!(eventloop.state.events.is_empty());
        }
    }

    #[tokio::test]
    async fn keepalive_handler_consumes_ready_pingresp_before_failing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut options = MqttOptions::new("ping-response", "localhost");
        options.set_keep_alive(1);
        let mut eventloop = EventLoop::new(options, 1);
        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, None));
        assert_eq!(
            eventloop.handle_keepalive_ping().await.unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        );
        let mut ping = [0; 2];
        peer.read_exact(&mut ping).await.unwrap();
        assert_eq!(ping, [0xc0, 0]);
        peer.write_all(&[0xd0, 0]).await.unwrap();
        assert_eq!(
            eventloop.handle_keepalive_ping().await.unwrap(),
            Event::Incoming(Packet::PingResp)
        );
        assert!(!eventloop.state.await_pingresp());
    }

    #[tokio::test]
    async fn keepalive_handler_completes_publish_notice_before_ready_pingresp() {
        use futures_util::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut options = MqttOptions::new("ping-response", "localhost");
        options.set_keep_alive(1).set_read_batch_size(1);
        let mut eventloop = EventLoop::new(options, 1);
        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, None));
        let (tx, notice) = PublishNoticeTx::new();
        let (packet, _) = eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Publish(Publish::new("a", QoS::AtLeastOnce, vec![1], None)),
                Some(TrackedNoticeTx::Publish(tx)),
            )
            .unwrap();
        let Some(Packet::Publish(publish)) = packet else {
            panic!("expected outgoing publish")
        };
        eventloop.state.events.clear();
        eventloop.handle_keepalive_ping().await.unwrap();
        peer.read_exact(&mut [0; 2]).await.unwrap();
        let [hi, lo] = publish.pkid.to_be_bytes();
        peer.write_all(&[0x40, 2, hi, lo, 0xd0, 0]).await.unwrap();

        assert!(matches!(
            eventloop.handle_keepalive_ping().await.unwrap(),
            Event::Incoming(Packet::PubAck(_))
        ));
        assert!(matches!(
            notice.wait_async().now_or_never(),
            Some(Ok(PublishResult::Qos1(_)))
        ));
        assert_eq!(
            eventloop.state.events.pop_front(),
            Some(Event::Incoming(Packet::PingResp))
        );
        assert!(!eventloop.state.await_pingresp());
    }

    // Keep feature-off notice storage at the pre-budget size. Each envelope
    // also carries the one inline delivery ID in its largest request (PUBLISH).
    #[cfg(all(
        target_arch = "x86_64",
        target_os = "linux",
        not(feature = "bounded-publish")
    ))]
    #[test]
    fn feature_off_publish_tracking_preserves_compact_request_storage() {
        #[cfg(not(feature = "ordered-shutdown"))]
        {
            assert_eq!(std::mem::size_of::<Option<PublishNoticeTx>>(), 16);
            assert_eq!(
                std::mem::size_of::<RequestEnvelope>(),
                240 + std::mem::size_of::<AckDelivery>()
            );
        }
        #[cfg(feature = "ordered-shutdown")]
        {
            assert_eq!(std::mem::size_of::<Option<PublishNoticeTx>>(), 32);
            assert_eq!(
                std::mem::size_of::<RequestEnvelope>(),
                296 + std::mem::size_of::<AckDelivery>()
            );
        }
    }

    #[tokio::test]
    #[cfg(feature = "bounded-publish")]
    async fn publish_budget_reserves_restored_work_before_opening_admission() {
        use crate::{
            AsyncClient, ClientError, PublishAdmissionPolicy, PublishBudgetError,
            PublishBudgetLimits, PublishOptions,
        };
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("budget-recovery", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let mut source = MqttState::builder(4).build();
        source
            .handle_outgoing_packet(Request::Publish(Publish::new(
                "a",
                QoS::AtLeastOnce,
                "data",
                None,
            )))
            .unwrap();
        let checkpoint = source.persisted_session(&options, Some(60), std::iter::empty());
        *store.session.lock().unwrap() = Some(checkpoint.clone());
        // Both the count and the byte limit must preflight the entire checkpoint atomically.
        for limits in [
            PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 4,
            },
            PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 5,
            },
        ] {
            let (client, mut driver) = AsyncClient::builder(options.clone())
                .publish_admission_policy(PublishAdmissionPolicy::EventLoopValidated)
                .publish_budget(limits)
                .build();
            assert!(matches!(
                client.try_publish("a", "data", PublishOptions::at_least_once()),
                Err(ClientError::PublishBudget {
                    reason: PublishBudgetError::TooLarge | PublishBudgetError::RecoveryPending,
                    ..
                })
            ));
            if limits.max_bytes == 4 {
                assert!(matches!(
                    driver.load_persisted_session_if_needed().await,
                    Err(ConnectionError::SessionRestore(
                        SessionRestoreError::PublishBudgetExceeded
                    ))
                ));
                assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
                assert!(driver.pending.is_empty());
                assert_eq!(store.current(), Some(checkpoint.clone()));
                drop(driver);
                assert!(matches!(
                    client.try_publish("a", "", PublishOptions::at_least_once()),
                    Err(ClientError::RequestChannelDisconnected(_))
                ));
            } else {
                driver.load_persisted_session_if_needed().await.unwrap();
                let snapshot = client.publish_budget_snapshot().unwrap();
                assert_eq!(
                    (
                        snapshot.outstanding,
                        snapshot.retained_bytes,
                        snapshot.recovery_pending
                    ),
                    (1, 5, false)
                );
                assert!(matches!(
                    client.try_publish("a", "data", PublishOptions::at_least_once()),
                    Err(ClientError::PublishBudget {
                        reason: PublishBudgetError::CountExhausted,
                        ..
                    })
                ));
                for _ in 0..8 {
                    driver.clean();
                }
                assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 1);
                driver.reset_session_state();
                assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
            }
        }
    }

    #[tokio::test]
    #[cfg(feature = "bounded-publish")]
    async fn fresh_checkpoint_load_rearms_recovery_without_a_session_key_transition() {
        use crate::{
            AsyncClient, ClientError, PublishBudgetError, PublishBudgetLimits, PublishOptions,
        };
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("budget-recovery", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (client, mut driver) = AsyncClient::builder(options.clone())
            .publish_budget(PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 4,
            })
            .build();
        driver.load_persisted_session_if_needed().await.unwrap();
        assert!(!client.publish_budget_snapshot().unwrap().recovery_pending);
        let mut source = MqttState::builder(4).build();
        source
            .handle_outgoing_packet(Request::Publish(Publish::new(
                "a",
                QoS::AtLeastOnce,
                "data",
                None,
            )))
            .unwrap();
        *store.session.lock().unwrap() =
            Some(source.persisted_session(&options, Some(60), std::iter::empty()));
        driver.session_store.loaded = false;
        // Exercise the loader directly: key-transition handling cannot close the gate here.
        assert!(matches!(
            driver.load_persisted_session_if_needed().await,
            Err(ConnectionError::SessionRestore(
                SessionRestoreError::PublishBudgetExceeded
            ))
        ));
        assert!(client.publish_budget_snapshot().unwrap().recovery_pending);
        assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
        assert!(matches!(
            client.try_publish("a", "", PublishOptions::new(QoS::AtMostOnce)),
            Err(ClientError::PublishBudget {
                reason: PublishBudgetError::RecoveryPending,
                ..
            })
        ));
    }

    #[tokio::test]
    #[cfg(feature = "bounded-publish")]
    async fn restored_pubrel_counts_as_outstanding_publish_and_failed_preflight_is_atomic() {
        use crate::{AsyncClient, PublishBudgetLimits};
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("budget-recovery", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let mut source = MqttState::builder(4).build();
        source
            .handle_outgoing_packet(Request::Publish(Publish::new(
                "a",
                QoS::ExactlyOnce,
                "data",
                None,
            )))
            .unwrap();
        source
            .handle_incoming_packet_with_effects(Incoming::PubRec(PubRec::new(1, None)))
            .unwrap();
        source
            .handle_outgoing_packet(Request::Publish(Publish::new(
                "a",
                QoS::AtLeastOnce,
                "data",
                None,
            )))
            .unwrap();
        let checkpoint = source.persisted_session(&options, Some(60), std::iter::empty());
        assert!(
            checkpoint
                .replay
                .iter()
                .any(|request| matches!(request, crate::PersistedRequest::PubRel(_)))
        );
        *store.session.lock().unwrap() = Some(checkpoint.clone());
        for count in [1, 2] {
            let (client, mut driver) = AsyncClient::builder(options.clone())
                .publish_budget(PublishBudgetLimits {
                    max_outstanding: count,
                    max_bytes: 5,
                })
                .build();
            if count == 1 {
                assert!(matches!(
                    driver.load_persisted_session_if_needed().await,
                    Err(ConnectionError::SessionRestore(
                        SessionRestoreError::PublishBudgetExceeded
                    ))
                ));
                assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
                assert!(driver.state.outbound_requests_drained());
                assert_eq!(store.current(), Some(checkpoint.clone()));
            } else {
                driver.load_persisted_session_if_needed().await.unwrap();
                let snapshot = client.publish_budget_snapshot().unwrap();
                assert_eq!((snapshot.outstanding, snapshot.retained_bytes), (2, 5));
                driver.reset_session_state();
                assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
            }
        }
    }

    #[tokio::test]
    async fn connection_timeout_display_is_specific() {
        let elapsed = tokio::time::timeout(
            std::time::Duration::from_millis(0),
            futures_util::future::pending::<()>(),
        )
        .await
        .unwrap_err();

        assert_eq!(
            ConnectionError::Timeout(elapsed).to_string(),
            "Connection timeout"
        );
    }

    #[cfg(feature = "websocket")]
    #[test]
    fn websocket_response_validation_display_includes_source() {
        let error = ConnectionError::ResponseValidation(
            crate::websockets::ValidationError::SubprotocolHeaderMissing,
        );

        assert_eq!(
            error.to_string(),
            "Websocket response validation error: Websocket response does not contain subprotocol header"
        );
    }

    #[derive(Debug)]
    struct FailingSessionStore;

    impl crate::SessionStore for FailingSessionStore {
        fn load<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<PersistedSession>, crate::SessionStoreError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(None) })
        }

        fn save<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
            _session: &'a PersistedSession,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                Err(Box::new(std::io::Error::other("session save failed"))
                    as crate::SessionStoreError)
            })
        }

        fn clear<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Debug)]
    struct SuccessfulSessionStore;

    impl crate::SessionStore for SuccessfulSessionStore {
        fn load<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<PersistedSession>, crate::SessionStoreError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(None) })
        }

        fn save<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
            _session: &'a PersistedSession,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async { Ok(()) })
        }

        fn clear<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Clone, Debug)]
    struct CapturingSessionStore {
        session: Arc<Mutex<Option<PersistedSession>>>,
        history: Arc<Mutex<Vec<PersistedSession>>>,
        fail_next_save: Arc<Mutex<bool>>,
    }

    impl CapturingSessionStore {
        fn new() -> Self {
            Self {
                session: Arc::new(Mutex::new(None)),
                history: Arc::new(Mutex::new(Vec::new())),
                fail_next_save: Arc::new(Mutex::new(false)),
            }
        }

        fn current(&self) -> Option<PersistedSession> {
            self.session.lock().unwrap().clone()
        }

        fn history(&self) -> Vec<PersistedSession> {
            self.history.lock().unwrap().clone()
        }

        fn fail_next_save(&self) {
            *self.fail_next_save.lock().unwrap() = true;
        }
    }

    impl crate::SessionStore for CapturingSessionStore {
        fn load<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<PersistedSession>, crate::SessionStoreError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(self.session.lock().unwrap().clone()) })
        }

        fn save<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
            session: &'a PersistedSession,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                if std::mem::take(&mut *self.fail_next_save.lock().unwrap()) {
                    return Err(Box::new(std::io::Error::other("session save failed"))
                        as crate::SessionStoreError);
                }
                *self.session.lock().unwrap() = Some(session.clone());
                self.history.lock().unwrap().push(session.clone());
                Ok(())
            })
        }

        fn clear<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                *self.session.lock().unwrap() = None;
                self.history.lock().unwrap().clear();
                Ok(())
            })
        }
    }

    #[derive(Clone, Debug)]
    struct TransientSessionStore {
        session: Arc<Mutex<Option<PersistedSession>>>,
        save_calls: Arc<Mutex<usize>>,
        clear_calls: Arc<Mutex<usize>>,
    }

    impl TransientSessionStore {
        fn new() -> Self {
            Self {
                session: Arc::new(Mutex::new(None)),
                save_calls: Arc::new(Mutex::new(0)),
                clear_calls: Arc::new(Mutex::new(0)),
            }
        }

        fn current(&self) -> Option<PersistedSession> {
            self.session.lock().unwrap().clone()
        }
    }

    impl crate::SessionStore for TransientSessionStore {
        fn load<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<PersistedSession>, crate::SessionStoreError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(self.session.lock().unwrap().clone()) })
        }

        fn save<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
            session: &'a PersistedSession,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                let mut calls = self.save_calls.lock().unwrap();
                *calls += 1;
                if *calls == 2 {
                    return Err(
                        Box::new(std::io::Error::other("transient session save failure"))
                            as crate::SessionStoreError,
                    );
                }
                *self.session.lock().unwrap() = Some(session.clone());
                Ok(())
            })
        }

        fn clear<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                let mut calls = self.clear_calls.lock().unwrap();
                *calls += 1;
                if *calls == 1 {
                    return Err(
                        Box::new(std::io::Error::other("transient session clear failure"))
                            as crate::SessionStoreError,
                    );
                }
                *self.session.lock().unwrap() = None;
                Ok(())
            })
        }
    }

    #[derive(Clone, Debug)]
    struct ClearFailingSessionStore {
        session: Arc<Mutex<Option<PersistedSession>>>,
        loads: Arc<Mutex<usize>>,
    }

    impl ClearFailingSessionStore {
        fn new() -> Self {
            Self {
                session: Arc::new(Mutex::new(None)),
                loads: Arc::new(Mutex::new(0)),
            }
        }

        fn current(&self) -> Option<PersistedSession> {
            self.session.lock().unwrap().clone()
        }

        fn load_count(&self) -> usize {
            *self.loads.lock().unwrap()
        }
    }

    impl crate::SessionStore for ClearFailingSessionStore {
        fn load<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<PersistedSession>, crate::SessionStoreError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                *self.loads.lock().unwrap() += 1;
                Ok(self.session.lock().unwrap().clone())
            })
        }

        fn save<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
            session: &'a PersistedSession,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                *self.session.lock().unwrap() = Some(session.clone());
                Ok(())
            })
        }

        fn clear<'a>(
            &'a self,
            _key: &'a crate::SessionStoreKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::SessionStoreError>> + Send + 'a>>
        {
            Box::pin(async {
                Err(Box::new(std::io::Error::other("session clear failed"))
                    as crate::SessionStoreError)
            })
        }
    }

    fn mark_local_session(eventloop: &mut EventLoop) {
        eventloop.session = SessionOwnership::Installed(SessionIdentity::new(&eventloop.options));
    }

    #[derive(Debug)]
    struct FlushFailingIo;

    impl AsyncRead for FlushFailingIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for FlushFailingIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("flush failed")))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct StaticAuthManager {
        response: Result<Option<AuthProperties>, String>,
    }

    impl crate::Authenticator for StaticAuthManager {
        fn start(
            &mut self,
            _context: crate::AuthContext<'_>,
        ) -> Result<Option<AuthProperties>, crate::AuthError> {
            Ok(None)
        }

        fn continue_auth(
            &mut self,
            _context: crate::AuthContext<'_>,
            _auth_prop: Option<AuthProperties>,
        ) -> Result<crate::AuthAction, crate::AuthError> {
            self.response
                .clone()
                .map(|props| props.map_or(crate::AuthAction::Complete, crate::AuthAction::Send))
                .map_err(crate::AuthError::from)
        }

        fn success(
            &mut self,
            _context: crate::AuthContext<'_>,
            _incoming: Option<AuthProperties>,
        ) -> Result<(), crate::AuthError> {
            Ok(())
        }

        fn failure(&mut self, _context: crate::AuthContext<'_>, _error: crate::AuthError) {}
    }

    fn build_connack_with_receive_max(receive_max: u16) -> ConnAck {
        ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: Some(ConnAckProperties {
                session_expiry_interval: None,
                receive_max: Some(receive_max),
                max_qos: None,
                retain_available: None,
                max_packet_size: None,
                assigned_client_identifier: None,
                topic_alias_max: None,
                reason_string: None,
                user_properties: vec![],
                wildcard_subscription_available: None,
                subscription_identifiers_available: None,
                shared_subscription_available: None,
                server_keep_alive: None,
                response_information: None,
                server_reference: None,
                authentication_method: None,
                authentication_data: None,
            }),
        }
    }

    fn build_connack_with_retain_available(retain_available: u8) -> ConnAck {
        ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: Some(ConnAckProperties {
                session_expiry_interval: None,
                receive_max: None,
                max_qos: None,
                retain_available: Some(retain_available),
                max_packet_size: None,
                assigned_client_identifier: None,
                topic_alias_max: None,
                reason_string: None,
                user_properties: vec![],
                wildcard_subscription_available: None,
                subscription_identifiers_available: None,
                shared_subscription_available: None,
                server_keep_alive: None,
                response_information: None,
                server_reference: None,
                authentication_method: None,
                authentication_data: None,
            }),
        }
    }

    fn build_connack_with_capabilities(
        max_qos: Option<u8>,
        wildcard_subscription_available: Option<u8>,
        subscription_identifiers_available: Option<u8>,
        shared_subscription_available: Option<u8>,
    ) -> ConnAck {
        let mut connack = build_connack_with_receive_max(10);
        let properties = connack.properties.as_mut().unwrap();
        properties.max_qos = max_qos;
        properties.wildcard_subscription_available = wildcard_subscription_available;
        properties.subscription_identifiers_available = subscription_identifiers_available;
        properties.shared_subscription_available = shared_subscription_available;
        connack
    }

    fn build_connack_with_authentication_method(authentication_method: Option<&str>) -> ConnAck {
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().authentication_method =
            authentication_method.map(str::to_owned);
        connack
    }

    fn mqtt5_non_success_connect_return_codes() -> [ConnectReturnCode; 21] {
        [
            ConnectReturnCode::UnspecifiedError,
            ConnectReturnCode::MalformedPacket,
            ConnectReturnCode::ProtocolError,
            ConnectReturnCode::ImplementationSpecificError,
            ConnectReturnCode::UnsupportedProtocolVersion,
            ConnectReturnCode::ClientIdentifierNotValid,
            ConnectReturnCode::BadUserNamePassword,
            ConnectReturnCode::NotAuthorized,
            ConnectReturnCode::ServerUnavailable,
            ConnectReturnCode::ServerBusy,
            ConnectReturnCode::Banned,
            ConnectReturnCode::BadAuthenticationMethod,
            ConnectReturnCode::TopicNameInvalid,
            ConnectReturnCode::PacketTooLarge,
            ConnectReturnCode::QuotaExceeded,
            ConnectReturnCode::PayloadFormatInvalid,
            ConnectReturnCode::RetainNotSupported,
            ConnectReturnCode::QoSNotSupported,
            ConnectReturnCode::UseAnotherServer,
            ConnectReturnCode::ServerMoved,
            ConnectReturnCode::ConnectionRateExceeded,
        ]
    }

    async fn read_packet_bytes(peer: &mut DuplexStream) -> Vec<u8> {
        let byte1 = peer.read_u8().await.unwrap();
        let mut multiplier = 1usize;
        let mut remaining_len = 0usize;
        let mut remaining_len_bytes = Vec::new();

        loop {
            let encoded_byte = peer.read_u8().await.unwrap();
            remaining_len_bytes.push(encoded_byte);
            remaining_len += usize::from(encoded_byte & 0x7F) * multiplier;
            if encoded_byte & 0x80 == 0 {
                break;
            }
            multiplier *= 128;
        }

        let mut payload = vec![0; remaining_len];
        peer.read_exact(&mut payload).await.unwrap();

        let mut packet = Vec::with_capacity(1 + remaining_len_bytes.len() + payload.len());
        packet.push(byte1);
        packet.extend(remaining_len_bytes);
        packet.extend(payload);
        packet
    }

    #[tokio::test]
    async fn admission_checkpoint_is_duplicate_but_first_wire_publish_is_not() {
        for qos in [QoS::AtLeastOnce, QoS::ExactlyOnce] {
            let store = CapturingSessionStore::new();
            let mut options = MqttOptions::new("test-client", "localhost");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store(store.clone());
            let restore_options = options.clone();
            let (mut eventloop, _) = EventLoop::new_for_async_client(options, 4);
            let (client, mut peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(client, Some(1024)));

            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain(Request::Publish(Publish::new(
                        "checkpoint/live",
                        qos,
                        vec![1, 2, 3],
                        None,
                    ))),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            let checkpoints = store.history();
            assert_eq!(
                checkpoints.len(),
                1,
                "admission must be the only pre-ack save"
            );
            let decoded = PersistedSession::decode(&checkpoints[0].encode().unwrap()).unwrap();
            let persisted = decoded
                .replay
                .iter()
                .find_map(|request| match request {
                    crate::PersistedRequest::Publish(publish) => Some(publish),
                    _ => None,
                })
                .expect("admission checkpoint must contain the publish");
            assert!(persisted.dup);
            assert_ne!(persisted.pkid, 0);

            // The live packet has been fed, but the explicit batch flush has not happened.
            // The admission checkpoint alone must already be a valid replay.
            let mut restored_before_flush = MqttState::builder(4).build();
            let replay = restored_before_flush
                .restore_persisted_session(&restore_options, &decoded)
                .unwrap();
            assert!(matches!(&replay[0], Request::Publish(publish) if publish.dup));
            assert_eq!(
                restored_before_flush
                    .outbound_diagnostics()
                    .packet_identifiers_in_use,
                1
            );

            eventloop
                .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
                .await
                .unwrap();
            assert_eq!(
                store.history().len(),
                1,
                "flush must not promote DUP with another save"
            );

            let mut bytes = BytesMut::from(read_packet_bytes(&mut peer).await.as_slice());
            match Packet::read(&mut bytes, Some(1024)).unwrap() {
                Packet::Publish(publish) => {
                    assert!(!publish.dup);
                    assert_eq!(publish.qos, qos);
                    assert_eq!(publish.pkid, persisted.pkid);
                }
                packet => panic!("expected live PUBLISH, got {packet:?}"),
            }

            let mut restored_after_flush = MqttState::builder(4).build();
            let replay = restored_after_flush
                .restore_persisted_session(&restore_options, &decoded)
                .unwrap();
            assert!(matches!(&replay[0], Request::Publish(publish) if publish.dup));
            assert_eq!(
                restored_after_flush
                    .outbound_diagnostics()
                    .packet_identifiers_in_use,
                1
            );
        }
    }

    #[tokio::test]
    async fn publish_batch_has_conservative_checkpoints_without_flush_save() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_max_request_batch(3)
            .set_session_store(store.clone());
        let (mut eventloop, _) = EventLoop::new_for_async_client(options, 4);
        let (client, mut peer) = tokio::io::duplex(4096);
        eventloop.network = Some(Network::new(client, Some(4096)));

        for index in 0_u8..3 {
            eventloop
                .queued
                .push_back(RequestEnvelope::plain(Request::Publish(Publish::new(
                    format!("batch/{index}"),
                    QoS::AtLeastOnce,
                    vec![index; usize::from(index) + 1],
                    None,
                ))));
        }

        assert!(
            eventloop
                .handle_ready_requests(&mut SchedulerScan::default())
                .await
                .unwrap()
        );
        let checkpoints = store.history();
        assert_eq!(checkpoints.len(), 3);
        let publishes: Vec<_> = checkpoints
            .last()
            .unwrap()
            .replay
            .iter()
            .filter_map(|request| match request {
                crate::PersistedRequest::Publish(publish) => Some(publish),
                _ => None,
            })
            .collect();
        assert_eq!(publishes.len(), 3);
        assert!(publishes.iter().all(|publish| publish.dup));
        let mut pkids: Vec<_> = publishes.iter().map(|publish| publish.pkid).collect();
        pkids.sort_unstable();
        pkids.dedup();
        assert_eq!(pkids.len(), 3);
        assert_eq!(
            eventloop
                .state
                .outbound_diagnostics()
                .packet_identifiers_in_use,
            3
        );

        for _ in 0..3 {
            let mut bytes = BytesMut::from(read_packet_bytes(&mut peer).await.as_slice());
            assert!(matches!(
                Packet::read(&mut bytes, Some(4096)).unwrap(),
                Packet::Publish(publish) if !publish.dup
            ));
        }
    }

    #[tokio::test]
    async fn readiness_can_advance_earlier_publish_only_after_its_checkpoint() {
        struct ObservingIo {
            checkpoints: Arc<Mutex<Vec<PersistedSession>>>,
            observed_checkpoint_counts: Arc<Mutex<Vec<usize>>>,
        }

        impl AsyncRead for ObservingIo {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }

        impl AsyncWrite for ObservingIo {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                self.observed_checkpoint_counts
                    .lock()
                    .unwrap()
                    .push(self.checkpoints.lock().unwrap().len());
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let store = CapturingSessionStore::new();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let io = ObservingIo {
            checkpoints: Arc::clone(&store.history),
            observed_checkpoint_counts: Arc::clone(&observed),
        };
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_max_request_batch(2)
            .set_session_store(store.clone());
        let (mut eventloop, _) = EventLoop::new_for_async_client(options, 2);
        let mut network = Network::new(io, Some(4096));
        network.set_backpressure_boundary(1);
        eventloop.network = Some(network);
        for topic in ["ready/first", "ready/second"] {
            eventloop
                .queued
                .push_back(RequestEnvelope::plain(Request::Publish(Publish::new(
                    topic,
                    QoS::AtLeastOnce,
                    vec![1],
                    None,
                ))));
        }

        eventloop
            .handle_ready_requests(&mut SchedulerScan::default())
            .await
            .unwrap();

        let observed = observed.lock().unwrap();
        assert!(!observed.is_empty());
        assert!(observed.iter().all(|count| *count >= 1));
        assert!(store.history()[0].replay.iter().any(
            |request| matches!(request, crate::PersistedRequest::Publish(publish) if publish.dup)
        ));
    }

    #[tokio::test]
    async fn isolated_qos_exchanges_keep_terminal_and_pubrel_save_counts() {
        for qos in [QoS::AtLeastOnce, QoS::ExactlyOnce] {
            let store = CapturingSessionStore::new();
            let mut options = MqttOptions::new("test-client", "localhost");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store(store.clone());
            let (mut eventloop, _) = EventLoop::new_for_async_client(options, 1);
            let (client, _peer) = tokio::io::duplex(4096);
            eventloop.network = Some(Network::new(client, Some(4096)));

            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain(Request::Publish(Publish::new(
                        "save/count",
                        qos,
                        vec![1],
                        None,
                    ))),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();
            eventloop
                .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
                .await
                .unwrap();
            assert_eq!(store.history().len(), 1);

            if qos == QoS::AtLeastOnce {
                let effects = eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubAck(PubAck::new(1, None)))
                    .unwrap();
                eventloop
                    .complete_read_batch(ReadBatch {
                        authentication: None,
                        outcome: ReadBatchOutcome::NoResponseWritten,
                        notices: effects.notices,
                    })
                    .await
                    .unwrap();
                assert_eq!(store.history().len(), 2);
            } else {
                let effects = eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubRec(PubRec::new(1, None)))
                    .unwrap();
                eventloop
                    .network
                    .as_mut()
                    .unwrap()
                    .write(effects.outgoing.expect("PUBREC must produce PUBREL"))
                    .await
                    .unwrap();
                eventloop
                    .complete_read_batch(ReadBatch {
                        authentication: None,
                        outcome: ReadBatchOutcome::ResponseWritten,
                        notices: effects.notices,
                    })
                    .await
                    .unwrap();
                assert_eq!(store.history().len(), 2);
                assert!(matches!(
                    store.history()[1].replay.as_slice(),
                    [crate::PersistedRequest::PubRel(crate::PersistedPubRel {
                        pkid: 1
                    })]
                ));

                let effects = eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubComp(PubComp::new(1, None)))
                    .unwrap();
                eventloop
                    .complete_read_batch(ReadBatch {
                        authentication: None,
                        outcome: ReadBatchOutcome::NoResponseWritten,
                        notices: effects.notices,
                    })
                    .await
                    .unwrap();
                assert_eq!(store.history().len(), 3);
            }

            assert!(store.current().unwrap().replay.is_empty());
            assert_eq!(
                eventloop
                    .state
                    .outbound_diagnostics()
                    .packet_identifiers_in_use,
                0
            );
        }
    }

    #[tokio::test]
    async fn terminal_save_failure_keeps_durable_owner_and_blocks_notice() {
        for qos in [QoS::AtLeastOnce, QoS::ExactlyOnce] {
            let store = CapturingSessionStore::new();
            let mut options = MqttOptions::new("test-client", "localhost");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store(store.clone());
            let (mut eventloop, _) = EventLoop::new_for_async_client(options, 1);
            let (client, _peer) = tokio::io::duplex(4096);
            eventloop.network = Some(Network::new(client, Some(4096)));
            let (notice_tx, notice) = PublishNoticeTx::new();

            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            eventloop
                .handle_request_internal(
                    RequestEnvelope::tracked_publish(
                        Publish::new("terminal/failure", qos, vec![1], None),
                        notice_tx,
                    ),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();
            eventloop
                .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
                .await
                .unwrap();

            if qos == QoS::ExactlyOnce {
                let effects = eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubRec(PubRec::new(1, None)))
                    .unwrap();
                eventloop
                    .network
                    .as_mut()
                    .unwrap()
                    .write(effects.outgoing.unwrap())
                    .await
                    .unwrap();
                eventloop
                    .complete_read_batch(ReadBatch {
                        authentication: None,
                        outcome: ReadBatchOutcome::ResponseWritten,
                        notices: effects.notices,
                    })
                    .await
                    .unwrap();
            }

            let effects = if qos == QoS::AtLeastOnce {
                eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubAck(PubAck::new(1, None)))
                    .unwrap()
            } else {
                eventloop
                    .state
                    .handle_incoming_packet_with_effects(Incoming::PubComp(PubComp::new(1, None)))
                    .unwrap()
            };
            store.fail_next_save();
            assert!(
                eventloop
                    .complete_read_batch(ReadBatch {
                        authentication: None,
                        outcome: ReadBatchOutcome::NoResponseWritten,
                        notices: effects.notices,
                    })
                    .await
                    .is_err()
            );

            assert!(matches!(
                notice.wait_async().await,
                Err(PublishNoticeError::SessionPersistence(_))
            ));
            let checkpoint = store.current().unwrap();
            if qos == QoS::AtLeastOnce {
                assert!(matches!(
                    checkpoint.replay.as_slice(),
                    [crate::PersistedRequest::Publish(publish)] if publish.pkid == 1
                ));
            } else {
                assert!(matches!(
                    checkpoint.replay.as_slice(),
                    [crate::PersistedRequest::PubRel(crate::PersistedPubRel {
                        pkid: 1
                    })]
                ));
            }
        }
    }

    #[tokio::test]
    async fn flush_failure_needs_no_dup_promotion_checkpoint() {
        for qos in [QoS::AtLeastOnce, QoS::ExactlyOnce] {
            let store = CapturingSessionStore::new();
            let mut options = MqttOptions::new("test-client", "localhost");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store(store.clone());
            let restore_options = options.clone();
            let (mut eventloop, _) = EventLoop::new_for_async_client(options, 1);
            eventloop.network = Some(Network::new(FlushFailingIo, Some(1024)));
            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain(Request::Publish(Publish::new(
                        "flush/failure",
                        qos,
                        vec![1],
                        None,
                    ))),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            assert!(
                eventloop
                    .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
                    .await
                    .is_err()
            );
            assert_eq!(store.history().len(), 1);
            let checkpoint = store.current().unwrap();
            assert!(matches!(
                checkpoint.replay.as_slice(),
                [crate::PersistedRequest::Publish(publish)] if publish.dup && publish.pkid == 1
            ));
            let mut restored = MqttState::builder(1).build();
            let replay = restored
                .restore_persisted_session(&restore_options, &checkpoint)
                .unwrap();
            assert!(matches!(&replay[0], Request::Publish(publish) if publish.dup));
            assert_eq!(restored.outbound_diagnostics().packet_identifiers_in_use, 1);
        }
    }

    async fn run_mqtt_connect_with_connack(
        mut options: MqttOptions,
        connack: ConnAck,
    ) -> (Result<ConnAck, ConnectionError>, Vec<u8>) {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            read_packet_bytes(&mut peer).await
        };

        tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker)
    }

    async fn run_mqtt_connect_with_raw_connack(
        mut options: MqttOptions,
        encoded_connack: &[u8],
        read_response: bool,
    ) -> (Result<ConnAck, ConnectionError>, Vec<u8>) {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            peer.write_all(encoded_connack).await.unwrap();
            if read_response {
                read_packet_bytes(&mut peer).await
            } else {
                Vec::new()
            }
        };

        tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker)
    }

    async fn run_mqtt_connect_with_connack_and_return_state(
        mut options: MqttOptions,
        connack: ConnAck,
    ) -> (Result<ConnAck, ConnectionError>, MqttState) {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        };

        let (result, ()) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        (result, state)
    }

    async fn run_mqtt_connect_with_connack_then_close(
        mut options: MqttOptions,
        connack: ConnAck,
    ) -> Result<ConnAck, ConnectionError> {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        };

        let (result, ()) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result
    }

    async fn run_mqtt_connect_with_stale_state_auth_method(
        mut options: MqttOptions,
        stale_authentication_method: Option<&str>,
        incoming: Vec<Packet>,
    ) -> Result<ConnAck, ConnectionError> {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            stale_authentication_method.map(str::to_owned),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            for packet in incoming {
                let mut encoded = BytesMut::new();
                packet.write(&mut encoded, None).unwrap();
                peer.write_all(&encoded).await.unwrap();
            }
        };

        let (result, ()) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result
    }

    async fn run_successful_mqtt_connect_with_connack(
        mut options: MqttOptions,
        connack: ConnAck,
    ) -> Result<ConnAck, ConnectionError> {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        };

        let (result, ()) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result
    }

    async fn run_successful_mqtt_connect_with_connack_and_return_options(
        mut options: MqttOptions,
        connack: ConnAck,
    ) -> (Result<ConnAck, ConnectionError>, MqttOptions) {
        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        };

        let (result, ()) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        (result, options)
    }

    fn push_pending(eventloop: &mut EventLoop, request: Request) {
        eventloop.pending.push_back(RequestEnvelope::plain(request));
    }

    fn pending_front_request(eventloop: &EventLoop) -> Option<&Request> {
        eventloop.pending.front().map(|envelope| &envelope.request)
    }

    fn eventloop_with_failing_session_store() -> EventLoop {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(FailingSessionStore);
        EventLoop::new_for_async_client(options, 1).0
    }

    fn eventloop_with_successful_session_store_and_failing_flush() -> EventLoop {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(SuccessfulSessionStore);
        let mut eventloop = EventLoop::new_for_async_client(options, 1).0;
        eventloop.network = Some(Network::new(FlushFailingIo, Some(1024)));
        eventloop
    }

    fn assert_persistence_message(message: &str) {
        assert!(
            message.contains("session save failed"),
            "unexpected persistence notice error: {message}"
        );
    }

    #[tokio::test]
    async fn read_batch_publish_notice_reports_persistence_failure_before_success() {
        let mut eventloop = eventloop_with_failing_session_store();
        let (notice_tx, notice) = PublishNoticeTx::new();
        let puback = PubAck::new(1, None);
        let batch = ReadBatch {
            authentication: None,
            outcome: ReadBatchOutcome::NoResponseWritten,
            notices: vec![DeferredNotice::Publish(
                notice_tx,
                PublishResult::Qos1(puback),
            )],
        };

        let err = eventloop.complete_read_batch(batch).await.unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        match notice.wait_async().await {
            Err(PublishNoticeError::SessionPersistence(message)) => {
                assert_persistence_message(&message);
            }
            result => panic!("unexpected publish notice result: {result:?}"),
        }
    }

    #[tokio::test]
    async fn deferred_redirect_cleanup_preserves_only_preexisting_events() {
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_authentication_method(Some("test-method".to_owned()));
        let mut eventloop = EventLoop::new(options, 1);
        let (tx, notice) = AuthNoticeTx::new();
        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(tx)),
            )
            .unwrap();
        let queued = eventloop.state.events.clone();
        assert!(!queued.is_empty());
        eventloop.pending_server_redirect =
            Some(PendingServerRedirect::DrainEvents(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("backup.example"),
            )));

        assert!(eventloop.clean_after_deferred_redirect_failure());
        assert_eq!(eventloop.state.events, queued);
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::Redirected
        );
        eventloop.clean();
        assert!(eventloop.state.events.is_empty());
    }

    #[tokio::test]
    async fn failed_batch_persistence_retains_server_redirect_for_next_poll() {
        let store = CapturingSessionStore::new();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("test-client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone())
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;
        store.fail_next_save();
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );
        let (notice_tx, notice) = PublishNoticeTx::new();
        let error = ReadBatchError {
            source: StateError::ServerRedirect(outcome.clone()),
            notices: vec![DeferredNotice::Publish(
                notice_tx,
                PublishResult::Qos1(PubAck::new(1, None)),
            )],
        };
        let preceding_publish = Publish::new("before/redirect", QoS::AtMostOnce, vec![1], None);
        let preceding_event = Event::Incoming(Incoming::Publish(preceding_publish));
        eventloop.state.events.push_back(preceding_event.clone());

        let persistence_error = eventloop.complete_failed_read_batch(error).await;
        assert!(matches!(
            persistence_error,
            ConnectionError::SessionStore(_)
        ));
        assert!(matches!(
            eventloop
                .handle_network_result(Err(persistence_error))
                .await,
            Err(ConnectionError::SessionStore(_))
        ));
        assert!(matches!(
            &eventloop.pending_server_redirect,
            Some(PendingServerRedirect::Checkpoint(pending)) if pending == &outcome
        ));
        assert!(matches!(
            notice.wait_async().await,
            Err(PublishNoticeError::SessionPersistence(_))
        ));

        assert_eq!(eventloop.poll().await.unwrap(), preceding_event);
        assert_eq!(eventloop.poll().await.unwrap(), Event::Redirect(outcome));
        assert!(eventloop.pending_server_redirect.is_none());
    }

    #[tokio::test]
    async fn read_batch_subscribe_notice_reports_persistence_failure_before_success() {
        let mut eventloop = eventloop_with_failing_session_store();
        let (notice_tx, notice) = SubscribeNoticeTx::new();
        let suback = SubAck {
            pkid: 1,
            return_codes: vec![SubscribeReasonCode::Success(QoS::AtMostOnce)],
            properties: None,
        };
        let batch = ReadBatch {
            authentication: None,
            outcome: ReadBatchOutcome::NoResponseWritten,
            notices: vec![DeferredNotice::Subscribe(notice_tx, suback)],
        };

        let err = eventloop.complete_read_batch(batch).await.unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        match notice.wait_async().await {
            Err(SubscribeNoticeError::SessionPersistence(message)) => {
                assert_persistence_message(&message);
            }
            result => panic!("unexpected subscribe notice result: {result:?}"),
        }
    }

    #[tokio::test]
    async fn read_batch_unsubscribe_notice_reports_persistence_failure_before_success() {
        let mut eventloop = eventloop_with_failing_session_store();
        let (notice_tx, notice) = UnsubscribeNoticeTx::new();
        let unsuback = UnsubAck {
            pkid: 1,
            reasons: vec![UnsubAckReason::Success],
            properties: None,
        };
        let batch = ReadBatch {
            authentication: None,
            outcome: ReadBatchOutcome::NoResponseWritten,
            notices: vec![DeferredNotice::Unsubscribe(notice_tx, unsuback)],
        };

        let err = eventloop.complete_read_batch(batch).await.unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        match notice.wait_async().await {
            Err(UnsubscribeNoticeError::SessionPersistence(message)) => {
                assert_persistence_message(&message);
            }
            result => panic!("unexpected unsubscribe notice result: {result:?}"),
        }
    }

    #[tokio::test]
    async fn tracked_qos0_notice_reports_persistence_failure_before_flush() {
        let mut eventloop = eventloop_with_failing_session_store();
        let (notice_tx, notice) = PublishNoticeTx::new();
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let err = eventloop
            .handle_request_internal(
                RequestEnvelope {
                    request: Request::Publish(publish(QoS::AtMostOnce)),
                    notice: Some(TrackedNoticeTx::Publish(notice_tx)),
                    replay: false,
                    replay_delay: ReplayDelay::Apply,
                    #[cfg(feature = "ordered-shutdown")]
                    meta: crate::disconnect::RequestMeta::new(),
                },
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        assert!(!should_flush);
        assert!(qos0_notices.is_empty());
        match notice.wait_async().await {
            Err(PublishNoticeError::SessionPersistence(message)) => {
                assert_persistence_message(&message);
            }
            result => panic!("unexpected publish notice result: {result:?}"),
        }
    }

    #[tokio::test]
    async fn read_batch_publish_notice_completes_when_flush_fails_after_persistence() {
        let mut eventloop = eventloop_with_successful_session_store_and_failing_flush();
        let (notice_tx, notice) = PublishNoticeTx::new();
        let puback = PubAck::new(1, None);
        let batch = ReadBatch {
            authentication: None,
            outcome: ReadBatchOutcome::NoResponseWritten,
            notices: vec![DeferredNotice::Publish(
                notice_tx,
                PublishResult::Qos1(puback.clone()),
            )],
        };

        let err = eventloop.complete_read_batch(batch).await.unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::MqttState(StateError::Deserialization(_))
        ));
        assert_eq!(
            notice.wait_async().await.unwrap(),
            PublishResult::Qos1(puback)
        );
    }

    #[tokio::test]
    async fn graceful_disconnect_fails_active_tracked_reauth_notice() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let (mut eventloop, _) = EventLoop::new_for_async_client(options, 10);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        let (notice_tx, notice) = AuthNoticeTx::new();
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        #[cfg(not(feature = "ordered-shutdown"))]
        assert_eq!(
            eventloop
                .handle_request_internal(
                    RequestEnvelope {
                        request: Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                        notice: Some(TrackedNoticeTx::Auth(notice_tx)),
                        replay: false,
                        replay_delay: ReplayDelay::Apply,
                    },
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap(),
            BatchControl::Continue
        );

        #[cfg(feature = "ordered-shutdown")]
        assert_eq!(
            eventloop
                .handle_request_internal(
                    RequestEnvelope {
                        request: Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                        notice: Some(TrackedNoticeTx::Auth(notice_tx)),
                        replay: false,
                        replay_delay: ReplayDelay::Apply,
                        meta: crate::disconnect::RequestMeta::new(),
                    },
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap(),
            BatchControl::Continue
        );

        assert!(eventloop.state.outbound_requests_drained());

        let handled = eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::Disconnect(Disconnect::new(
                    DisconnectReasonCode::NormalDisconnection,
                ))),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(handled, BatchControl::Stop);
        assert!(eventloop.pending_disconnect.is_some());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::ConnectionClosed
        );
        assert!(eventloop.state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Failed {
                    kind: crate::AuthExchangeKind::Reauthentication,
                    reason: crate::AuthFailureReason::ConnectionClosed,
                    ..
                })
            )
        }));
    }

    #[tokio::test]
    async fn mqtt_connect_accepts_matching_connack_authentication_method() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let connack = build_connack_with_authentication_method(Some("test-method"));

        let result = run_successful_mqtt_connect_with_connack(options, connack)
            .await
            .unwrap();

        assert_eq!(
            result.properties.unwrap().authentication_method.as_deref(),
            Some("test-method")
        );
    }

    #[tokio::test]
    async fn mqtt_connect_accepts_connack_without_authentication_method_when_connect_omits_it() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let result = run_successful_mqtt_connect_with_connack(options, connack)
            .await
            .unwrap();

        assert!(result.properties.is_none());
    }

    #[tokio::test]
    async fn mqtt_connect_keeps_configured_keep_alive_as_reconnect_baseline() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_keep_alive(60);
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().server_keep_alive = Some(1);

        let (result, options) =
            run_successful_mqtt_connect_with_connack_and_return_options(options, connack).await;

        result.unwrap();
        assert_eq!(options.keep_alive(), Duration::from_secs(60));
    }

    #[test]
    fn eventloop_keep_alive_uses_each_connack_or_the_configured_baseline() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_keep_alive(30);
        let (mut eventloop, _) = EventLoop::new_for_async_client(options, 1);

        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().server_keep_alive = Some(5);
        eventloop.apply_connack_keep_alive(&connack);
        assert_eq!(eventloop.effective_keep_alive, Duration::from_secs(5));

        connack.properties.as_mut().unwrap().server_keep_alive = Some(45);
        eventloop.apply_connack_keep_alive(&connack);
        assert_eq!(eventloop.effective_keep_alive, Duration::from_secs(45));

        connack.properties.as_mut().unwrap().server_keep_alive = None;
        eventloop.apply_connack_keep_alive(&connack);
        assert_eq!(eventloop.effective_keep_alive, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn mqtt_connect_tracks_identity_only_for_configured_authentication_callbacks() {
        #[derive(Debug)]
        struct AsyncAuthority;

        impl crate::AsyncAuthenticator for AsyncAuthority {
            fn respond(
                &self,
                _context: crate::AsyncAuthContext,
                _challenge: crate::AsyncAuthChallenge,
            ) -> crate::AuthFuture {
                Box::pin(async { Ok(crate::AuthAction::Complete) })
            }
        }

        for mode in 0..3 {
            let mut state = MqttState::builder(10).build();
            match mode {
                1 => state.set_authenticator(Some(Arc::new(Mutex::new(StaticAuthManager {
                    response: Ok(None),
                })))),
                2 => state.set_async_authenticator(Some(Arc::new(AsyncAuthority))),
                _ => {}
            }
            for client_id in ["first-client", "second-client", ""] {
                let (client, mut peer) = tokio::io::duplex(1024);
                let mut network = Network::new(client, Some(1024));
                let mut options = MqttOptions::new(client_id, "localhost");
                let mut connack = build_connack_with_receive_max(10);
                let effective_id = if client_id.is_empty() {
                    connack
                        .properties
                        .as_mut()
                        .unwrap()
                        .assigned_client_identifier = Some("assigned-client".into());
                    "assigned-client"
                } else {
                    client_id
                };
                let broker = async {
                    let _connect = read_packet_bytes(&mut peer).await;
                    let mut bytes = BytesMut::new();
                    connack.write(&mut bytes).unwrap();
                    peer.write_all(&bytes).await.unwrap();
                };
                let (result, ()) =
                    tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
                result.unwrap();
                assert_eq!(options.client_id(), effective_id);
                assert_eq!(
                    state.auth_client_id,
                    if mode == 0 { "" } else { effective_id }
                );
                if mode == 0 {
                    assert_eq!(state.auth_client_id.capacity(), 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn mqtt_connect_resets_outgoing_packet_size_before_each_connack() {
        for negotiated in [Some(32), Some(128), None] {
            let (client, mut peer) = tokio::io::duplex(1024);
            let mut network = Network::new(client, Some(1024));
            network.set_max_outgoing_size(Some(1));
            let mut options = MqttOptions::new("test-client", "localhost");
            let mut state = MqttState::builder(10).build();
            let mut connack = build_connack_with_receive_max(10);
            connack.properties.as_mut().unwrap().max_packet_size = negotiated;

            let broker = async {
                let _connect = read_packet_bytes(&mut peer).await;
                let mut encoded_connack = BytesMut::new();
                connack.write(&mut encoded_connack).unwrap();
                peer.write_all(&encoded_connack).await.unwrap();
            };
            let (result, ()) =
                tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);

            result.unwrap();
            assert_eq!(network.max_outgoing_size(), negotiated);
        }
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_unexpected_packet_before_connack() {
        let options = MqttOptions::new("test-client", "localhost");

        let result =
            run_mqtt_connect_with_stale_state_auth_method(options, None, vec![Packet::PingReq])
                .await;

        assert!(matches!(
            result,
            Err(ConnectionError::NotConnAck(packet))
                if matches!(
                    &*packet,
                    Packet::PingReq
                )
        ));
    }

    #[tokio::test]
    async fn mqtt_connect_adopts_assigned_client_identifier() {
        let options = MqttOptions::new("", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack
            .properties
            .as_mut()
            .unwrap()
            .assigned_client_identifier = Some("server-assigned-client".to_owned());

        let (result, options) =
            run_successful_mqtt_connect_with_connack_and_return_options(options, connack).await;

        result.unwrap();
        assert_eq!(options.client_id(), "server-assigned-client");
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_assigned_client_identifier_for_explicit_client_id() {
        let options = MqttOptions::new("explicit-client", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack
            .properties
            .as_mut()
            .unwrap()
            .assigned_client_identifier = Some("server-assigned-client".to_owned());

        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );
        let broker = async {
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            read_packet_bytes(&mut peer).await
        };

        let mut options = options;
        let (result, disconnect_bytes) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(options.client_id(), "explicit-client");
        assert_eq!(
            disconnect_bytes,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_missing_assigned_client_identifier_for_empty_client_id() {
        let options = MqttOptions::new("", "localhost");
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_properties_without_assigned_client_identifier_for_empty_client_id()
     {
        let options = MqttOptions::new("", "localhost");
        let connack = build_connack_with_receive_max(10);

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_empty_assigned_client_identifier_for_empty_client_id() {
        let options = MqttOptions::new("", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack
            .properties
            .as_mut()
            .unwrap()
            .assigned_client_identifier = Some(String::new());

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_returns_client_identifier_not_valid_rejection() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::ClientIdentifierNotValid,
            properties: None,
        };

        let result = run_successful_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::ConnectionRefused(
                ConnectReturnCode::ClientIdentifierNotValid
            ))
        ));
    }

    #[tokio::test]
    async fn mqtt_connect_correlates_both_connack_redirect_reasons_and_references() {
        for (code, reason) in [
            (
                ConnectReturnCode::UseAnotherServer,
                RedirectReason::UseAnotherServer,
            ),
            (ConnectReturnCode::ServerMoved, RedirectReason::ServerMoved),
        ] {
            let options = MqttOptions::new("test-client", "localhost");
            let mut connack = build_connack_with_receive_max(10);
            connack.code = code;
            connack.properties.as_mut().unwrap().server_reference =
                Some("backup.example:8883".to_owned());

            let result = run_successful_mqtt_connect_with_connack(options, connack).await;
            assert!(matches!(
                result,
                Err(ConnectionError::Redirect(RedirectError {
                    outcome: RedirectOutcome {
                        reason: actual_reason,
                        server_reference: Some(ref reference),
                        source: RedirectSource::ConnAck,
                    },
                    failure: RedirectFailure::Disabled,
                })) if actual_reason == reason && reference == "backup.example:8883"
            ));
        }
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_refused_connack_with_session_present() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = [0x20, 0x03, 0x01, 0x86, 0x00];

        let (result, disconnect) = run_mqtt_connect_with_raw_connack(options, &connack, true).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_invalid_and_duplicate_connack_capabilities() {
        for property_type in [0x24, 0x25, 0x28, 0x29, 0x2A] {
            let invalid = [
                0x20,
                0x05, // remaining length
                0x00, // acknowledge flags
                0x00, // success
                0x02, // property length
                property_type,
                0x02, // invalid value
            ];
            let duplicate = [
                0x20,
                0x07, // remaining length
                0x00, // acknowledge flags
                0x00, // success
                0x04, // property length
                property_type,
                0x00,
                property_type,
                0x01,
            ];

            for connack in [&invalid[..], &duplicate[..]] {
                let options = MqttOptions::new("test-client", "localhost");
                let (result, disconnect) =
                    run_mqtt_connect_with_raw_connack(options, connack, true).await;

                assert!(
                    matches!(
                        result,
                        Err(ConnectionError::MqttState(StateError::Deserialization(
                            MqttError::ProtocolError
                        )))
                    ),
                    "property {property_type:?} returned {result:?}"
                );
                assert_eq!(
                    disconnect,
                    vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
                );
            }
        }
    }

    #[test]
    fn refused_connack_validation_rejects_session_present_for_every_non_success_reason_code() {
        for code in mqtt5_non_success_connect_return_codes() {
            let connack = ConnAck {
                session_present: true,
                code,
                properties: None,
            };

            let err = validate_connack_session_present_for_reason_code(&connack).unwrap_err();

            assert!(
                matches!(err, StateError::Deserialization(MqttError::ProtocolError)),
                "reason code {code:?} returned {err:?}"
            );
        }
    }

    #[test]
    fn refused_connack_validation_accepts_session_absent_for_every_non_success_reason_code() {
        for code in mqtt5_non_success_connect_return_codes() {
            let connack = ConnAck {
                session_present: false,
                code,
                properties: None,
            };

            validate_connack_session_present_for_reason_code(&connack)
                .unwrap_or_else(|err| panic!("reason code {code:?} returned {err:?}"));
        }
    }

    #[tokio::test]
    async fn refused_connack_with_session_present_preserves_protocol_error_after_peer_close() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = [0x20, 0x03, 0x01, 0x86, 0x00];

        let (result, response) = run_mqtt_connect_with_raw_connack(options, &connack, false).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert!(response.is_empty());
    }

    #[tokio::test]
    async fn mqtt_connect_reuses_assigned_client_identifier_on_reconnect() {
        let options = MqttOptions::new("", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack
            .properties
            .as_mut()
            .unwrap()
            .assigned_client_identifier = Some("server-assigned-client".to_owned());
        let (result, mut options) =
            run_successful_mqtt_connect_with_connack_and_return_options(options, connack).await;
        result.unwrap();

        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let broker = async {
            let connect_bytes = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            connect_bytes
        };

        let (result, connect_bytes) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result.unwrap();
        let mut stream = BytesMut::from(&connect_bytes[..]);
        let packet = Packet::read(&mut stream, Some(1024)).unwrap();

        match packet {
            Packet::Connect(connect, _, _) => {
                assert_eq!(connect.client_id, "server-assigned-client");
            }
            packet => panic!("expected CONNECT packet, got {packet:?}"),
        }
    }

    #[tokio::test]
    async fn mqtt_connect_reuses_configured_session_expiry_after_connack_override() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_session_expiry_interval(Some(60));
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().session_expiry_interval = Some(300);

        let (result, mut options) =
            run_successful_mqtt_connect_with_connack_and_return_options(options, connack).await;
        result.unwrap();
        assert_eq!(options.session_expiry_interval(), Some(60));

        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );
        let connack = build_connack_with_receive_max(10);
        let broker = async {
            let connect_bytes = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            connect_bytes
        };

        let (result, connect_bytes) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result.unwrap();
        let mut stream = BytesMut::from(&connect_bytes[..]);

        match Packet::read(&mut stream, Some(1024)).unwrap() {
            Packet::Connect(connect, _, _) => assert_eq!(
                connect
                    .properties
                    .and_then(|properties| properties.session_expiry_interval),
                Some(60)
            ),
            packet => panic!("expected CONNECT packet, got {packet:?}"),
        }
    }

    #[tokio::test]
    async fn mqtt_connect_refreshes_state_authentication_method_from_mutated_options() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("new-method".to_owned()));
        options.set_auth_manager(Arc::new(Mutex::new(StaticAuthManager {
            response: Ok(Some(AuthProperties {
                method: Some("new-method".to_owned()),
                data: None,
                reason: None,
                user_properties: vec![],
            })),
        })));
        let auth = Auth::new(
            AuthReasonCode::Continue,
            Some(AuthProperties {
                method: Some("new-method".to_owned()),
                data: None,
                reason: None,
                user_properties: vec![],
            }),
        );
        let connack = build_connack_with_authentication_method(Some("new-method"));

        let result = run_mqtt_connect_with_stale_state_auth_method(
            options,
            Some("old-method"),
            vec![Packet::Auth(auth), Packet::ConnAck(connack)],
        )
        .await
        .unwrap();

        assert_eq!(
            result.properties.unwrap().authentication_method.as_deref(),
            Some("new-method")
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_missing_connack_authentication_method() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_failure_resets_initial_auth_exchange() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let mut connack = build_connack_with_authentication_method(None);
        connack.code = ConnectReturnCode::BadAuthenticationMethod;
        let properties = connack.properties.as_mut().unwrap();
        properties.receive_max = None;
        properties.authentication_data = Some(Bytes::from_static(b"failure data"));

        let (result, state) =
            run_mqtt_connect_with_connack_and_return_state(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::ConnectionRefused(
                ConnectReturnCode::BadAuthenticationMethod
            ))
        ));
        assert!(state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Failed {
                    kind: crate::AuthExchangeKind::InitialConnect,
                    reason: crate::AuthFailureReason::ConnectionClosed,
                    ..
                })
            )
        }));
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_success_with_data_without_an_authentication_method() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = b"\x20\x07\x00\x00\x04\x16\x00\x01x";
        let (result, disconnect) = run_mqtt_connect_with_raw_connack(options, connack, true).await;
        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_protocol_error_resets_initial_auth_exchange() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let (result, state) =
            run_mqtt_connect_with_connack_and_return_state(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert!(state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Failed {
                    kind: crate::AuthExchangeKind::InitialConnect,
                    reason: crate::AuthFailureReason::ConnectionClosed,
                    ..
                })
            )
        }));
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_mismatched_connack_authentication_method() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let connack = build_connack_with_authentication_method(Some("other-method"));

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    #[tokio::test]
    async fn mqtt_connect_rejects_connack_authentication_method_when_connect_omits_it() {
        let options = MqttOptions::new("test-client", "localhost");
        let connack = build_connack_with_authentication_method(Some("test-method"));

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    /// [MQTT-3.1.2-28] Server MUST NOT return Response Information when
    /// Request Response Information is absent (defaults to 0).
    #[tokio::test]
    async fn mqtt_connect_rejects_connack_response_information_when_request_response_info_is_absent()
     {
        let options = MqttOptions::new("test-client", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().response_information =
            Some("response-data".to_owned());

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    /// [MQTT-3.1.2-28] Server MUST NOT return Response Information when
    /// Request Response Information is 0.
    #[tokio::test]
    async fn mqtt_connect_rejects_connack_response_information_when_request_response_info_is_zero()
    {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_request_response_info(Some(0));
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().response_information =
            Some("response-data".to_owned());

        let (result, disconnect) = run_mqtt_connect_with_connack(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
        assert_eq!(
            disconnect,
            vec![0xE0, 0x02, DisconnectReasonCode::ProtocolError as u8, 0x00]
        );
    }

    /// [MQTT-3.1.2-28] Server MUST NOT return Response Information in any
    /// CONNACK when Request Response Information is absent (defaults to 0).
    #[tokio::test]
    async fn refused_connack_rejects_response_information_when_request_response_info_is_absent() {
        let options = MqttOptions::new("test-client", "localhost");
        let mut connack = build_connack_with_receive_max(10);
        connack.code = ConnectReturnCode::BadUserNamePassword;
        connack.properties.as_mut().unwrap().response_information =
            Some("response-data".to_owned());

        let result = run_mqtt_connect_with_connack_then_close(options, connack).await;

        assert!(matches!(
            result,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                MqttError::ProtocolError
            )))
        ));
    }

    /// [MQTT-3.1.2-28] Server MAY return Response Information when
    /// Request Response Information is 1.
    #[tokio::test]
    async fn mqtt_connect_accepts_connack_response_information_when_request_response_info_is_one() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_request_response_info(Some(1));
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().response_information =
            Some("response-data".to_owned());

        let result = run_successful_mqtt_connect_with_connack(options, connack)
            .await
            .unwrap();

        assert_eq!(
            result.properties.unwrap().response_information.as_deref(),
            Some("response-data")
        );
    }

    fn build_eventloop(clean_start: bool) -> EventLoop {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_clean_start(clean_start);

        let (eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop
    }

    fn build_eventloop_with_pending(clean_start: bool) -> EventLoop {
        let mut eventloop = build_eventloop(clean_start);
        push_pending(&mut eventloop, Request::PingReq);
        eventloop
    }

    fn publish(qos: QoS) -> Publish {
        Publish::new("hello/world", qos, "payload", None)
    }

    fn subscribe() -> Subscribe {
        Subscribe::new(SubscribeFilter::new("hello/world", QoS::AtMostOnce), None)
    }

    #[test]
    fn partial_replay_preserves_publish_order_across_queues_and_checkpoint() {
        for cleanup in [
            EventLoop::clean as fn(&mut EventLoop),
            #[cfg(feature = "ordered-shutdown")]
            |eventloop| eventloop.discard_shutdown_work(false),
        ] {
            let mut options = MqttOptions::new("replay-order", "localhost");
            options
                .set_clean_start(false)
                .set_session_store(CapturingSessionStore::new());
            let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 4);
            for pkid in [1, 2, 3] {
                let packet = eventloop
                    .state
                    .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
                    .unwrap();
                assert!(matches!(packet, Some(Packet::Publish(publish)) if publish.pkid == pkid));
            }
            eventloop.clean();

            let sent = eventloop.pending.pop_front().unwrap();
            let (packet, _) = eventloop
                .state
                .handle_replayed_outgoing_packet_with_notice(sent.request, sent.notice)
                .unwrap();
            assert!(matches!(packet, Some(Packet::Publish(publish)) if publish.pkid == 1));
            eventloop
                .queued
                .push_back(eventloop.pending.pop_front().unwrap());

            let checkpoint_ids = |eventloop: &EventLoop| {
                let SessionSave(Some((_, _, checkpoint))) = eventloop.persisted_session_save()
                else {
                    panic!("expected a session checkpoint");
                };
                checkpoint
                    .replay
                    .into_iter()
                    .map(|request| {
                        let crate::PersistedRequest::Publish(publish) = request else {
                            panic!("expected a checkpointed PUBLISH");
                        };
                        publish.pkid
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(checkpoint_ids(&eventloop), [1, 2, 3]);

            cleanup(&mut eventloop);
            let pending_ids: Vec<_> = eventloop
                .pending
                .iter()
                .map(|envelope| {
                    let Request::Publish(publish) = &envelope.request else {
                        panic!("expected a pending PUBLISH");
                    };
                    publish.pkid
                })
                .collect();
            assert_eq!(pending_ids, [1, 2, 3]);
            assert_eq!(checkpoint_ids(&eventloop), [1, 2, 3]);
        }
    }

    #[test]
    fn interrupted_replay_preserves_pubrel_receipt_order_in_queues_and_checkpoints() {
        for (cleanup, leave_buffered) in [
            (EventLoop::clean as fn(&mut EventLoop), true),
            (EventLoop::clean, false),
            #[cfg(feature = "ordered-shutdown")]
            (
                |eventloop: &mut EventLoop| eventloop.discard_shutdown_work(false),
                true,
            ),
        ] {
            let mut options = MqttOptions::new("pubrel-order", "localhost");
            options
                .set_clean_start(false)
                .set_session_store(CapturingSessionStore::new());
            let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 4);
            for _ in 0..5 {
                eventloop
                    .state
                    .handle_outgoing_packet(Request::Publish(publish(QoS::ExactlyOnce)))
                    .unwrap();
            }
            for pkid in [4, 2, 3] {
                eventloop
                    .state
                    .handle_incoming_packet(Incoming::PubRec(PubRec::new(pkid, None)))
                    .unwrap();
            }
            eventloop.clean();

            let publish = eventloop.pending.pop_front().unwrap();
            let (packet, _) = eventloop
                .state
                .handle_replayed_outgoing_packet_with_notice(publish.request, publish.notice)
                .unwrap();
            assert!(matches!(packet, Some(Packet::Publish(publish)) if publish.pkid == 1));
            eventloop
                .state
                .handle_incoming_packet(Incoming::PubRec(PubRec::new(1, None)))
                .unwrap();
            // Leave the later PUBLISH buffered while older PUBRELs make progress.
            let buffered_publish = eventloop.pending.pop_front().unwrap();
            assert!(
                matches!(&buffered_publish.request, Request::Publish(publish) if publish.pkid == 5)
            );
            let pubrel = eventloop.pending.pop_front().unwrap();
            let (packet, _) = eventloop
                .state
                .handle_replayed_outgoing_packet_with_notice(pubrel.request, pubrel.notice)
                .unwrap();
            assert!(matches!(packet, Some(Packet::PubRel(pubrel)) if pubrel.pkid == 4));
            if leave_buffered {
                eventloop
                    .queued
                    .push_back(eventloop.pending.pop_front().unwrap());
            } else {
                for pkid in [2, 3] {
                    let pubrel = eventloop.pending.pop_front().unwrap();
                    let (packet, _) = eventloop
                        .state
                        .handle_replayed_outgoing_packet_with_notice(pubrel.request, pubrel.notice)
                        .unwrap();
                    assert!(matches!(packet, Some(Packet::PubRel(pubrel)) if pubrel.pkid == pkid));
                }
            }

            eventloop.pending.push_back(buffered_publish);
            eventloop
                .pending
                .push_back(RequestEnvelope::plain(Request::Disconnect(
                    Disconnect::new(DisconnectReasonCode::NormalDisconnection),
                )));

            let packet_id = |request: &Request| match request {
                Request::PubRel(pubrel) => pubrel.pkid,
                Request::Publish(publish) => publish.pkid,
                _ => panic!("expected a replayed PUBLISH or PUBREL"),
            };
            let checkpoint_ids = |eventloop: &EventLoop| {
                let SessionSave(Some((_, _, checkpoint))) = eventloop.persisted_session_save()
                else {
                    panic!("expected a session checkpoint");
                };
                eventloop
                    .state
                    .clone()
                    .restore_persisted_session(&eventloop.options, &checkpoint)
                    .unwrap()
                    .iter()
                    .map(packet_id)
                    .collect::<Vec<_>>()
            };
            assert_eq!(checkpoint_ids(&eventloop), [4, 2, 3, 1, 5]);

            cleanup(&mut eventloop);
            assert!(matches!(
                eventloop.pending.pop_back().unwrap().request,
                Request::Disconnect(_)
            ));
            let pending_ids: Vec<_> = eventloop
                .pending
                .iter()
                .map(|envelope| packet_id(&envelope.request))
                .collect();
            assert_eq!(pending_ids, [4, 2, 3, 1, 5]);
            assert_eq!(checkpoint_ids(&eventloop), [4, 2, 3, 1, 5]);
        }
    }

    #[test]
    fn discarding_queued_pubrel_preserves_pubrel_handed_off_from_state() {
        for terminal in [false, true] {
            let options = MqttOptions::new("pubrel-handoff", "localhost");
            let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 2);
            for pkid in 1..=4 {
                eventloop
                    .state
                    .handle_outgoing_packet(Request::Publish(publish(QoS::ExactlyOnce)))
                    .unwrap();
                eventloop
                    .state
                    .handle_incoming_packet(Incoming::PubRec(PubRec::new(pkid, None)))
                    .unwrap();
            }
            eventloop.clean();

            // Interrupt replay with both sent and unsent PUBRELs left to discard.
            for pkid in 1..=2 {
                let envelope = eventloop.pending.pop_front().unwrap();
                let (packet, _) = eventloop
                    .state
                    .handle_replayed_outgoing_packet_with_notice(envelope.request, envelope.notice)
                    .unwrap();
                assert!(matches!(packet, Some(Packet::PubRel(pubrel)) if pubrel.pkid == pkid));
            }
            eventloop.clean();
            let replay_ids: Vec<_> = eventloop
                .pending
                .iter()
                .map(|envelope| {
                    let Request::PubRel(pubrel) = &envelope.request else {
                        panic!("expected a pending PUBREL");
                    };
                    pubrel.pkid
                })
                .collect();
            assert_eq!(replay_ids, [1, 2, 3, 4]);

            if terminal {
                eventloop
                    .queued
                    .push_back(eventloop.pending.pop_front().unwrap());
            }

            eventloop
                .state
                .handle_outgoing_packet(Request::Publish(publish(QoS::ExactlyOnce)))
                .unwrap();
            eventloop
                .state
                .handle_incoming_packet(Incoming::PubRec(PubRec::new(5, None)))
                .unwrap();
            let mut handed_off = eventloop.state.clean();
            assert_eq!(eventloop.diagnostics().outbound.outgoing_pubrel_replay, 5);

            if terminal {
                eventloop.drop_unprocessed_requests();
            } else {
                assert_eq!(
                    eventloop.drain_pending_as_failed(NoticeFailureReason::SessionReset),
                    4
                );
            }
            assert!(eventloop.pending_is_empty());
            let outbound = eventloop.diagnostics().outbound;
            assert_eq!(outbound.outgoing_pubrel_replay, 1);
            assert_eq!(outbound.packet_identifiers_in_use, 5);
            assert!(matches!(
                eventloop.state.handle_outgoing_packet(handed_off.pop().unwrap()).unwrap(),
                Some(Packet::PubRel(pubrel)) if pubrel.pkid == 5
            ));
            assert_eq!(eventloop.diagnostics().outbound.outgoing_pubrel_replay, 0);
        }
    }

    fn fill_publish_window(eventloop: &mut EventLoop) {
        eventloop
            .state
            .seed_outgoing_publish(1, publish(QoS::AtLeastOnce));
        eventloop.state.inflight = 1;
        eventloop.state.rebuild_outbound_pkid_index();
    }

    #[test]
    fn diagnostics_reports_fresh_eventloop_state() {
        let options = MqttOptions::new("test-client", "localhost");
        let (eventloop, _request_tx) = EventLoop::new_for_async_client(options, 4);

        let diagnostics = eventloop.diagnostics();

        assert!(!diagnostics.connected);
        assert!(!diagnostics.disconnecting);
        assert!(!diagnostics.disconnect_complete);
        assert_eq!(diagnostics.queues.pending_replay_len, 0);
        assert_eq!(diagnostics.queues.queued_len, 0);
        assert_eq!(diagnostics.queues.pending_len, 0);
        assert_eq!(diagnostics.queues.requests_rx_len, 0);
        assert_eq!(diagnostics.queues.control_requests_rx_len, 0);
        assert_eq!(diagnostics.queues.immediate_disconnect_rx_len, 0);
        assert!(diagnostics.outbound.outbound_drained);
        assert!(!diagnostics.session.session_store_configured);
        assert!(!diagnostics.session.session_store_loaded);
        assert!(!diagnostics.session.session_store_clear_pending);
        assert!(!diagnostics.session.local_session_state_matches_client_id);
        assert!(!diagnostics.session.broker_only_session_resume);
        assert_eq!(
            diagnostics.config.configured_read_batch_size,
            eventloop.options.read_batch_size()
        );
        assert_eq!(
            diagnostics.config.effective_read_batch_size,
            eventloop.effective_read_batch_size()
        );
        assert_eq!(
            diagnostics.config.max_request_batch,
            eventloop.options.max_request_batch()
        );
    }

    #[cfg(feature = "tracing")]
    #[test]
    fn public_clean_advances_generation_once_after_establishment() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        eventloop.clean();
        assert_eq!(eventloop.telemetry.connection_generation(), 0);

        eventloop.telemetry.begin_attempt();
        eventloop.telemetry.mark_connection_established();
        eventloop.clean();
        eventloop.clean();

        assert_eq!(eventloop.telemetry.connection_generation(), 1);
        let reconnect = eventloop.telemetry.begin_attempt();
        assert_eq!(reconnect.connection_generation, 1);
        assert_eq!(reconnect.attempt_in_generation, 1);
        assert!(reconnect.connection_generation > 0);
    }

    #[test]
    fn diagnostics_reports_eventloop_queues_and_connection_state() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx, control_request_tx, immediate_disconnect_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(4),
            );
        request_tx
            .try_send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();
        control_request_tx
            .try_send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();
        immediate_disconnect_tx
            .try_send(RequestEnvelope::plain(Request::DisconnectNow(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .unwrap();
        push_pending(&mut eventloop, Request::PingReq);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::PingReq));
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            None,
        ));
        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;
        eventloop.broker_only_session_resume = true;

        let diagnostics = eventloop.diagnostics();

        assert!(diagnostics.connected);
        assert!(diagnostics.disconnecting);
        assert_eq!(diagnostics.queues.pending_replay_len, 1);
        assert_eq!(diagnostics.queues.queued_len, 1);
        assert_eq!(diagnostics.queues.pending_len, 2);
        assert_eq!(
            diagnostics.queues.pending_len,
            diagnostics.queues.pending_replay_len + diagnostics.queues.queued_len
        );
        assert_eq!(diagnostics.queues.requests_rx_len, 1);
        assert_eq!(diagnostics.queues.control_requests_rx_len, 1);
        assert_eq!(diagnostics.queues.immediate_disconnect_rx_len, 1);
        assert!(diagnostics.session.session_store_loaded);
        assert!(diagnostics.session.local_session_state_matches_client_id);
        assert!(diagnostics.session.broker_only_session_resume);
    }

    #[cfg(feature = "stream")]
    fn eventloop_with_network() -> (EventLoop, Sender<RequestEnvelope>, DuplexStream) {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
        let (client, peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        (eventloop, request_tx, peer)
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn eventloop_stream_yields_pending_event() {
        use futures_util::{StreamExt, pin_mut};

        let (mut eventloop, _request_tx, _peer) = eventloop_with_network();
        eventloop
            .state
            .events
            .push_back(Event::Outgoing(Outgoing::PingReq));

        let stream = eventloop.into_stream();
        pin_mut!(stream);

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        );
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn eventloop_stream_ends_on_requests_done() {
        use futures_util::{StreamExt, pin_mut};

        let (eventloop, request_tx, _peer) = eventloop_with_network();
        drop(request_tx);

        let stream = eventloop.into_stream();
        pin_mut!(stream);

        assert!(stream.next().await.is_none());
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn eventloop_stream_remains_usable_after_cancelled_next() {
        use futures_util::{StreamExt, pin_mut};

        let (eventloop, request_tx, _peer) = eventloop_with_network();
        let stream = eventloop.into_stream();
        pin_mut!(stream);

        {
            let next = stream.next();
            tokio::pin!(next);
            tokio::select! {
                result = &mut next => panic!("stream unexpectedly completed: {result:?}"),
                () = time::sleep(Duration::from_millis(10)) => {}
            }
        }

        request_tx
            .send_async(RequestEnvelope::plain(Request::PingReq))
            .await
            .unwrap();

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        );
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn eventloop_stream_yields_non_terminal_errors() {
        use futures_util::{StreamExt, pin_mut};

        let (eventloop, _request_tx, peer) = eventloop_with_network();
        drop(peer);

        let stream = eventloop.into_stream();
        pin_mut!(stream);

        assert!(matches!(stream.next().await, Some(Err(_))));
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn eventloop_stream_reconnects_after_non_terminal_error() {
        use futures_util::{StreamExt, pin_mut};

        let (peer_tx, peer_rx) = flume::bounded(2);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_clean_start(false);
        options.set_keep_alive(0);
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        eventloop
            .state
            .seed_outgoing_publish(1, publish(QoS::AtLeastOnce));
        eventloop.state.inflight = 1;
        mark_local_session(&mut eventloop);

        let broker = tokio::spawn(async move {
            let connack = ConnAck {
                session_present: true,
                code: ConnectReturnCode::Success,
                properties: None,
            };

            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            drop(peer);

            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        });

        let stream = eventloop.into_stream();
        pin_mut!(stream);

        assert!(matches!(
            stream.next().await,
            Some(Ok(Event::Incoming(Packet::ConnAck(ref connack)))) if connack.session_present
        ));

        assert!(matches!(
            stream.next().await,
            Some(Err(error)) if !matches!(error, ConnectionError::RequestsDone)
        ));

        assert!(matches!(
            stream.next().await,
            Some(Ok(Event::Incoming(Packet::ConnAck(ref connack)))) if connack.session_present
        ));

        broker.await.unwrap();
    }

    fn next_after_blocked_publish(request: Request) -> Option<Request> {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_outgoing_inflight_upper_limit(1);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop.queued.push_back(RequestEnvelope::plain(request));

        eventloop
            .next_scheduled_request()
            .map(|envelope| envelope.request)
    }

    #[test]
    fn scheduler_sends_control_after_receive_max_blocked_publish() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_outgoing_inflight_upper_limit(1);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Subscribe(subscribe())));

        let envelope = eventloop.next_scheduled_request().unwrap();

        assert!(!envelope.replay);
        assert!(matches!(&envelope.request, Request::Subscribe(_)));
        match eventloop
            .state
            .handle_outgoing_packet(envelope.request)
            .unwrap()
        {
            Some(Packet::Subscribe(subscribe)) => assert_ne!(subscribe.pkid, 1),
            packet => panic!("expected subscribe packet, got {packet:?}"),
        }
        assert!(matches!(
            eventloop
                .queued
                .drain()
                .next()
                .map(|envelope| envelope.request),
            Some(Request::Publish(_))
        ));
    }

    #[test]
    fn scheduler_does_not_let_qos0_publish_pass_blocked_publish() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_outgoing_inflight_upper_limit(1);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))));

        assert!(eventloop.next_scheduled_request().is_none());
    }

    #[test]
    fn scheduler_allows_each_progress_and_control_class_after_blocked_publish() {
        assert!(matches!(
            next_after_blocked_publish(Request::PubAck(PubAck::new(7, None))),
            Some(Request::PubAck(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::PubRec(PubRec::new(8, None))),
            Some(Request::PubRec(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::PubRel(PubRel::new(9, None))),
            Some(Request::PubRel(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::PubComp(PubComp::new(10, None))),
            Some(Request::PubComp(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::PingReq),
            Some(Request::PingReq)
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::Subscribe(subscribe())),
            Some(Request::Subscribe(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::Unsubscribe(Unsubscribe::new("hello/world", None))),
            Some(Request::Unsubscribe(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::Auth(Auth::new(
                AuthReasonCode::ReAuthenticate,
                None
            ))),
            Some(Request::Auth(_))
        ));
        assert!(matches!(
            next_after_blocked_publish(Request::Disconnect(Disconnect::new(
                DisconnectReasonCode::NormalDisconnection
            ))),
            Some(Request::Disconnect(_))
        ));
    }

    #[test]
    fn scheduler_allows_restored_pubrel_when_publish_quota_is_full() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_outgoing_inflight_upper_limit(1);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        eventloop.state.seed_outgoing_pubrel_replay(2);
        eventloop.state.rebuild_outbound_pkid_index();
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain_replay(Request::PubRel(PubRel::new(
                2, None,
            ))));

        let envelope = eventloop.next_scheduled_request().unwrap();
        assert!(envelope.replay);
        assert!(matches!(&envelope.request, Request::PubRel(pubrel) if pubrel.pkid == 2));
        eventloop
            .state
            .handle_replayed_outgoing_packet_with_notice(envelope.request, None)
            .unwrap();
        assert_eq!(eventloop.state.inflight(), 1);
    }

    #[test]
    fn scheduler_unsubscribe_after_blocked_publish_uses_non_conflicting_packet_id() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_outgoing_inflight_upper_limit(1);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Unsubscribe(
                Unsubscribe::new("hello/world", None),
            )));

        let envelope = eventloop.next_scheduled_request().unwrap();

        assert!(!envelope.replay);
        assert!(matches!(&envelope.request, Request::Unsubscribe(_)));
        match eventloop
            .state
            .handle_outgoing_packet(envelope.request)
            .unwrap()
        {
            Some(Packet::Unsubscribe(unsubscribe)) => assert_ne!(unsubscribe.pkid, 1),
            packet => panic!("expected unsubscribe packet, got {packet:?}"),
        }
    }

    #[test]
    fn scheduler_preserves_sendable_publish_before_later_control() {
        let (mut eventloop, _request_tx) =
            EventLoop::new_for_async_client(MqttOptions::new("test-client", "localhost"), 1);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtLeastOnce,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Subscribe(subscribe())));

        let envelope = eventloop.next_scheduled_request().unwrap();

        assert!(!envelope.replay);
        assert!(matches!(&envelope.request, Request::Publish(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn control_flood_yields_to_keepalive_without_normal_request_sources() {
        let mut options = MqttOptions::new("control-fairness", "localhost");
        options.set_keep_alive(1);
        let (mut eventloop, requests, control, _immediate) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(1),
            );
        // Disable the buffered normal-request fast path, while leaving the
        // independent control channel available throughout arbitration.
        drop(requests);
        let (socket, _peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(socket, Some(64)));
        eventloop.keepalive_timeout = Some(Box::pin(time::sleep(Duration::from_secs(1))));
        time::advance(Duration::from_secs(1)).await;
        let deadline = Instant::now();
        for _ in 0..16 {
            control
                .send_async(RequestEnvelope::plain(Request::Unsubscribe(
                    Unsubscribe::new("probe", None),
                )))
                .await
                .unwrap();
            match eventloop.next_ready().await {
                PollReady::KeepAlive => {
                    assert_eq!(Instant::now(), deadline);
                    return;
                }
                PollReady::Control(_) => {}
                _ => panic!("unexpected arbitration source"),
            }
        }
        panic!("control traffic suppressed keepalive without normal request sources");
    }

    #[tokio::test]
    async fn immediate_disconnect_waits_for_buffered_public_event() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx, _control_request_tx, immediate_disconnect_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(1),
            );
        let (client, _peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(client, Some(64)));
        eventloop
            .state
            .events
            .push_back(Event::Outgoing(Outgoing::PingResp));
        immediate_disconnect_tx
            .send_async(RequestEnvelope::plain(Request::DisconnectNow(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .await
            .unwrap();

        let buffered = eventloop.select().await.unwrap();
        let disconnect = eventloop.select().await.unwrap();

        assert_eq!(buffered, Event::Outgoing(Outgoing::PingResp));
        assert_eq!(disconnect, Event::Outgoing(Outgoing::Disconnect));
    }

    #[tokio::test]
    async fn closing_request_sources_wakes_an_idle_connected_poll() {
        let mut options = MqttOptions::new("closed-idle-client", "localhost");
        options.set_keep_alive(0);
        let (mut eventloop, requests, control, immediate) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(1),
            );
        let (socket, _peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(socket, Some(64)));
        let polling = eventloop.select();
        tokio::pin!(polling);
        assert!(polling.as_mut().now_or_never().is_none());
        drop((requests, control, immediate));
        let error = time::timeout(Duration::from_secs(1), polling)
            .await
            .expect("closing request sources must wake arbitration")
            .unwrap_err();
        assert!(matches!(error, ConnectionError::RequestsDone));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sustained_request_flood_allows_ready_network_read() {
        const CHANNEL_CAPACITY: usize = 10;

        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_max_request_batch(1);
        let (mut eventloop, request_tx, _control_request_tx, _immediate_disconnect_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(CHANNEL_CAPACITY),
            );
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let mut network = Network::new(client, Some(64 * 1024));
        network.set_max_outgoing_size(Some(64 * 1024));
        eventloop.network = Some(network);

        for _ in 0..CHANNEL_CAPACITY {
            request_tx
                .try_send(RequestEnvelope::plain(Request::Publish(publish(
                    QoS::AtMostOnce,
                ))))
                .unwrap();
        }
        peer.write_all(&[0xD0, 0x00]).await.unwrap();
        let drain = tokio::spawn(async move {
            let mut bytes = [0; 4096];
            while peer.read(&mut bytes).await.unwrap_or(0) != 0 {}
        });

        let mut outgoing_before_read = 0;
        loop {
            let event = time::timeout(Duration::from_secs(5), eventloop.select())
                .await
                .expect("request flood should make finite progress")
                .expect("event loop should process request flood");
            match event {
                Event::Outgoing(Outgoing::Publish(0)) => {
                    outgoing_before_read += 1;
                    assert!(
                        outgoing_before_read <= usize::from(MAX_REQUEST_BURST),
                        "ready network read was starved"
                    );
                    // Refill every consumed request so success cannot depend on exhausting
                    // a finite producer. Both sources remain ready until the read wins.
                    request_tx
                        .try_send(RequestEnvelope::plain(Request::Publish(publish(
                            QoS::AtMostOnce,
                        ))))
                        .unwrap();
                }
                Event::Incoming(Packet::PingResp) => break,
                event => panic!("unexpected event during request flood: {event:?}"),
            }
        }
        drain.abort();
    }

    #[tokio::test]
    async fn select_admits_control_request_after_ready_publish_backlog_snapshot() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_max_request_batch(1);
        let (mut eventloop, request_tx, control_request_tx, _immediate_disconnect_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Unbounded,
            );
        let (client, _peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        network.set_max_outgoing_size(Some(1024));
        eventloop.network = Some(network);

        request_tx
            .send_async(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))))
            .await
            .unwrap();
        request_tx
            .send_async(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))))
            .await
            .unwrap();
        control_request_tx
            .send_async(RequestEnvelope::plain(Request::Disconnect(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .await
            .unwrap();

        let first = time::timeout(Duration::from_secs(1), eventloop.select())
            .await
            .expect("timed out waiting for first request")
            .expect("select should not fail");
        request_tx
            .send_async(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))))
            .await
            .unwrap();
        let second = time::timeout(Duration::from_secs(1), eventloop.select())
            .await
            .expect("timed out waiting for second request")
            .expect("select should not fail");
        let third = time::timeout(Duration::from_secs(1), eventloop.select())
            .await
            .expect("timed out waiting for control request")
            .expect("select should not fail");

        assert!(matches!(first, Event::Outgoing(Outgoing::Publish(_))));
        assert!(matches!(second, Event::Outgoing(Outgoing::Publish(_))));
        assert!(matches!(third, Event::Outgoing(Outgoing::Disconnect)));
    }

    fn publish_properties_with_alias(alias: u16) -> PublishProperties {
        PublishProperties {
            topic_alias: Some(alias),
            ..Default::default()
        }
    }

    fn publish_with_alias(topic: &str, qos: QoS, alias: u16) -> Publish {
        Publish::new(
            topic,
            qos,
            "payload",
            Some(publish_properties_with_alias(alias)),
        )
    }

    #[tokio::test]
    async fn poll_closes_connection_after_incoming_topic_alias_exceeds_client_max() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_topic_alias_max(Some(5));
        let mut eventloop = EventLoop::new(options, 1);
        let (client, mut peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(client, Some(1024)));

        peer.write_all(&[0x30, 0x07, 0x00, 0x01, b'a', 0x03, 0x23, 0x00, 0x06])
            .await
            .unwrap();

        let err = time::timeout(Duration::from_secs(1), eventloop.poll())
            .await
            .expect("poll should return after protocol-error disconnect")
            .unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::MqttState(StateError::Deserialization(MqttError::ProtocolViolation(
                DisconnectReasonCode::TopicAliasInvalid
            )))
        ));
        assert!(eventloop.network.is_none());
        assert!(eventloop.state.events.is_empty());

        let mut response = [0; 4];
        peer.read_exact(&mut response).await.unwrap();
        assert_eq!(
            response,
            [
                0xE0,
                0x02,
                DisconnectReasonCode::TopicAliasInvalid as u8,
                0x00
            ]
        );
    }

    #[tokio::test]
    async fn poll_surfaces_incoming_session_taken_over_disconnect() {
        let options = MqttOptions::new("test-client", "localhost");
        let mut eventloop = EventLoop::new(options, 1);
        let (client, mut peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(client, Some(1024)));

        peer.write_all(&[
            0xE0,
            0x02,
            DisconnectReasonCode::SessionTakenOver as u8,
            0x00,
        ])
        .await
        .unwrap();

        let event = time::timeout(Duration::from_secs(1), eventloop.poll())
            .await
            .expect("poll should return after inbound disconnect")
            .unwrap();

        assert!(matches!(
            event,
            Event::Incoming(Incoming::Disconnect(Disconnect {
                reason_code: DisconnectReasonCode::SessionTakenOver,
                ..
            }))
        ));
        assert!(eventloop.network.is_some());

        let err = eventloop.poll().await.unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::MqttState(StateError::ServerDisconnect {
                reason_code: DisconnectReasonCode::SessionTakenOver,
                reason_string: None,
            })
        ));
        assert!(eventloop.network.is_none());
        assert!(eventloop.state.events.is_empty());
    }

    #[tokio::test]
    async fn transport_loss_delivers_reauthentication_failure_before_connection_cleanup() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let mut eventloop = EventLoop::new(options, 1);
        let (notice_tx, notice) = AuthNoticeTx::new();
        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(notice_tx)),
            )
            .unwrap();
        eventloop.state.events.clear();
        let (client, peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        drop(peer);

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Auth(AuthEvent::Failed {
                kind: crate::AuthExchangeKind::Reauthentication,
                reason: crate::AuthFailureReason::ConnectionClosed,
                ..
            })
        ));
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::ConnectionClosed
        );
        assert!(eventloop.pending_connection_error.is_some());
        assert!(matches!(
            eventloop.poll().await.unwrap_err(),
            ConnectionError::MqttState(StateError::ConnectionAborted)
        ));
        assert!(eventloop.state.events.is_empty());
        assert!(eventloop.pending_connection_error.is_none());
        assert!(eventloop.network.is_none());
    }

    #[tokio::test]
    async fn rejected_async_reauthentication_delivers_events_before_connection_cleanup() {
        #[derive(Debug)]
        struct RejectContinuation;
        impl crate::AsyncAuthenticator for RejectContinuation {
            fn respond(
                &self,
                _: crate::AsyncAuthContext,
                challenge: crate::AsyncAuthChallenge,
            ) -> crate::AuthFuture {
                Box::pin(async move {
                    if matches!(challenge, crate::AsyncAuthChallenge::Continue { .. }) {
                        Err(crate::AuthError::Failed("rejected".into()))
                    } else {
                        Ok(crate::AuthAction::Complete)
                    }
                })
            }
        }

        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        options.set_async_authenticator(Arc::new(RejectContinuation));
        let mut eventloop = EventLoop::new(options, 1);
        let (notice_tx, notice) = AuthNoticeTx::new();
        eventloop
            .state
            .handle_outgoing_packet_with_notice_async(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(notice_tx)),
                false,
            )
            .await
            .unwrap();
        eventloop.state.events.clear();

        let (client, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        let auth = Auth::new(
            AuthReasonCode::Continue,
            Some(AuthProperties {
                method: Some("test-method".into()),
                data: Some(Bytes::from_static(b"broker challenge")),
                reason: Some("broker reason".into()),
                user_properties: vec![("broker".into(), "value".into())],
            }),
        );
        let mut packet = BytesMut::new();
        auth.write(&mut packet).unwrap();
        peer.write_all(&packet).await.unwrap();

        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Incoming::Auth(auth))
        );
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Auth(AuthEvent::Continue {
                kind: crate::AuthExchangeKind::Reauthentication,
                ..
            })
        ));
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Auth(AuthEvent::Failed {
                kind: crate::AuthExchangeKind::Reauthentication,
                reason: crate::AuthFailureReason::AuthenticationFailed(_),
                ..
            })
        ));
        assert!(eventloop.network.is_some());
        assert!(eventloop.pending_connection_error.is_some());
        assert!(matches!(
            notice.wait_async().await.unwrap_err(),
            crate::AuthNoticeError::AuthenticationFailed(_)
        ));

        assert!(matches!(
            eventloop.poll().await.unwrap_err(),
            ConnectionError::MqttState(StateError::AuthError(_))
        ));
        assert!(eventloop.network.is_none());
        assert!(eventloop.pending_connection_error.is_none());
        assert!(eventloop.state.events.is_empty());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn broker_disconnect_during_reauthentication_delivers_failure_before_cleanup() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let mut eventloop = EventLoop::new(options, 1);
        let (notice_tx, notice) = AuthNoticeTx::new();
        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(notice_tx)),
            )
            .unwrap();
        eventloop.state.events.clear();

        let (client, mut peer) = tokio::io::duplex(64);
        eventloop.network = Some(Network::new(client, Some(1024)));
        peer.write_all(&[0xE0, 0x02, DisconnectReasonCode::NotAuthorized as u8, 0x00])
            .await
            .unwrap();

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Incoming::Disconnect(Disconnect {
                reason_code: DisconnectReasonCode::NotAuthorized,
                ..
            }))
        ));
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Auth(AuthEvent::Failed {
                kind: crate::AuthExchangeKind::Reauthentication,
                reason: crate::AuthFailureReason::BrokerDisconnected(
                    DisconnectReasonCode::NotAuthorized
                ),
                ..
            })
        ));
        assert!(eventloop.network.is_some());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::AuthNoticeError::BrokerDisconnected(DisconnectReasonCode::NotAuthorized)
        );

        assert!(matches!(
            eventloop.poll().await.unwrap_err(),
            ConnectionError::MqttState(StateError::ServerDisconnect {
                reason_code: DisconnectReasonCode::NotAuthorized,
                reason_string: None,
            })
        ));
        assert!(eventloop.network.is_none());
        assert!(eventloop.state.events.is_empty());
    }

    #[test]
    fn eventloop_new_keeps_internal_sender_alive() {
        let options = MqttOptions::new("test-client", "localhost");
        let eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.requests_rx.try_recv(),
            Err(TryRecvError::Empty)
        ));
    }

    #[test]
    fn async_client_constructor_path_allows_channel_shutdown() {
        let options = MqttOptions::new("test-client", "localhost");
        let (eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        drop(request_tx);

        assert!(matches!(
            eventloop.requests_rx.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn clean_drops_ack_requests_drained_from_channel() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 3);
        request_tx
            .send(RequestEnvelope::plain(Request::PubAck(PubAck::new(
                7, None,
            ))))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::PubRec(PubRec::new(
                8, None,
            ))))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();

        eventloop.clean();

        assert_eq!(eventloop.pending_len(), 1);
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::PingReq)
        ));
    }

    #[test]
    fn reconnect_boundary_discards_late_manual_acks_and_preserves_other_requests() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx, control_tx, _) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(4),
            );
        eventloop.clean();
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::PubAck(PubAck::new(
                5, None,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::PubRec(PubRec::new(
                6, None,
            ))));
        request_tx
            .send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();
        control_tx
            .send(RequestEnvelope::plain(Request::PubAck(PubAck::new(
                7, None,
            ))))
            .unwrap();
        control_tx
            .send(RequestEnvelope::plain(Request::PubRec(PubRec::new(
                8, None,
            ))))
            .unwrap();
        control_tx
            .send(RequestEnvelope::plain(Request::Subscribe(Subscribe::new(
                SubscribeFilter::new("preserved/#", QoS::AtLeastOnce),
                None,
            ))))
            .unwrap();

        eventloop.discard_pending_manual_acknowledgements();

        assert_eq!(eventloop.pending_len(), 2);
        assert!(
            eventloop.pending.iter().all(|envelope| !matches!(
                envelope.request,
                Request::PubAck(_) | Request::PubRec(_)
            ))
        );
        assert!(eventloop.requests_rx.is_empty());
        assert!(eventloop.control_requests_rx.is_empty());
    }

    #[test]
    fn clean_drops_ack_requests_drained_from_queued_scheduler() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 3);
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::PubAck(PubAck::new(
                7, None,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::PubRec(PubRec::new(
                8, None,
            ))));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::PingReq));

        eventloop.clean();

        assert_eq!(eventloop.pending_len(), 1);
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::PingReq)
        ));
    }

    #[test]
    fn clean_rewrites_alias_only_pending_publish_when_mapping_is_known() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.state.set_broker_topic_alias_max(10);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "hello/replay",
                QoS::AtMostOnce,
                4,
            )))
            .unwrap();

        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 4),
            )))
            .unwrap();

        eventloop.clean();

        assert_eq!(eventloop.pending_len(), 1);
        match pending_front_request(&eventloop) {
            Some(Request::Publish(publish)) => {
                assert_eq!(publish.topic, Bytes::from_static(b"hello/replay"));
                assert_eq!(
                    publish
                        .properties
                        .as_ref()
                        .and_then(|props| props.topic_alias),
                    None
                );
            }
            request => panic!("expected replay publish, got {request:?}"),
        }
        assert_eq!(eventloop.state.broker_topic_alias_max(), 0);
    }

    #[test]
    fn clean_uses_earlier_drained_publish_to_rewrite_later_alias_only_publish() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 2);

        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("fresh/topic", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )))
            .unwrap();

        eventloop.clean();

        assert_eq!(eventloop.pending_len(), 2);
        assert!(matches!(
            eventloop.pending.pop_front().map(|envelope| envelope.request),
            Some(Request::Publish(publish)) if publish.topic == Bytes::from_static(b"fresh/topic")
        ));
        assert!(matches!(
            eventloop.pending.pop_front().map(|envelope| envelope.request),
            Some(Request::Publish(publish)) if publish.topic == Bytes::from_static(b"fresh/topic")
        ));
    }

    #[test]
    fn clean_prefers_earlier_replay_alias_mapping_over_stale_previous_mapping() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 2);
        eventloop.state.set_broker_topic_alias_max(10);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "stale/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();

        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("fresh/topic", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )))
            .unwrap();

        eventloop.clean();

        assert_eq!(eventloop.pending_len(), 2);
        _ = eventloop.pending.pop_front();
        assert!(matches!(
            eventloop.pending.pop_front().map(|envelope| envelope.request),
            Some(Request::Publish(publish)) if publish.topic == Bytes::from_static(b"fresh/topic")
        ));
    }

    #[test]
    fn clean_fails_tracked_alias_only_publish_when_mapping_is_unknown() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        let (notice_tx, notice) = PublishNoticeTx::new();

        request_tx
            .send(RequestEnvelope::tracked_publish(
                publish_with_alias("", QoS::AtLeastOnce, 5),
                notice_tx,
            ))
            .unwrap();

        eventloop.clean();

        assert!(eventloop.pending_is_empty());
        assert_eq!(
            notice.wait().unwrap_err(),
            PublishNoticeError::TopicAliasReplayUnavailable(5)
        );
    }

    #[test]
    fn strict_cleanup_repairs_aliases_without_retaining_external_snapshot() {
        let options = MqttOptions::new("test-client", "localhost");
        let (_client, mut eventloop) = crate::AsyncClient::builder(options)
            .publish_admission_policy(crate::PublishAdmissionPolicy::RequireNegotiatedCapabilities)
            .build();
        eventloop.state.set_broker_topic_alias_max(1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "previous/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )));

        eventloop.clean();

        assert!(eventloop.reconnect_topic_aliases.is_none());
        assert!(
            matches!(pending_front_request(&eventloop), Some(Request::Publish(publish))
            if publish.topic == Bytes::from_static(b"previous/topic")
                && publish.properties.as_ref().unwrap().topic_alias.is_none())
        );
    }

    #[tokio::test]
    #[cfg(feature = "bounded-publish")]
    #[allow(deprecated)]
    async fn budget_only_admission_preserves_external_alias_repair() {
        let options = MqttOptions::new("test-client", "localhost");
        let (client, mut eventloop) = crate::AsyncClient::builder(options)
            .publish_budget(crate::PublishBudgetLimits {
                max_outstanding: 4,
                max_bytes: 128 * 1024,
            })
            .build();
        eventloop.state.set_broker_topic_alias_max(1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "previous/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();
        eventloop.clean();
        assert!(eventloop.reconnect_topic_aliases.is_some());

        let notice = client
            .try_publish_tracked(
                "",
                Vec::<u8>::new(),
                crate::PublishOptions::new(QoS::AtLeastOnce).properties(PublishProperties {
                    topic_alias: Some(1),
                    ..Default::default()
                }),
            )
            .unwrap();
        eventloop.prepare_pending_topic_aliases_for_reconnect();

        assert!(eventloop.reconnect_topic_aliases.is_none());
        assert!(
            matches!(pending_front_request(&eventloop), Some(Request::Publish(publish))
            if publish.topic == Bytes::from_static(b"previous/topic")
                && publish.properties.as_ref().unwrap().topic_alias.is_none())
        );
        let envelope = eventloop.pending.pop_front().unwrap();
        let (packet, flush_notice) = eventloop
            .state
            .handle_outgoing_packet_with_notice(envelope.request, envelope.notice)
            .unwrap();
        assert!(flush_notice.is_none());
        let Some(Packet::Publish(publish)) = packet else {
            panic!("expected repaired publish")
        };
        eventloop
            .state
            .handle_incoming_packet(Incoming::PubAck(PubAck::new(publish.pkid, None)))
            .unwrap();
        assert_eq!(notice.wait_completion_async().await, Ok(()));
    }

    #[tokio::test]
    async fn external_alias_snapshot_is_released_on_terminal_shutdown() {
        let options = MqttOptions::new("test-client", "localhost");
        let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
        eventloop.state.set_broker_topic_alias_max(1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "previous/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();
        eventloop.clean();
        assert!(eventloop.reconnect_topic_aliases.is_some());

        client.try_disconnect_now().unwrap();
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::RequestsDone)
        ));

        assert!(eventloop.reconnect_topic_aliases.is_none());
    }

    #[tokio::test]
    async fn external_alias_snapshot_is_released_when_reconnect_is_cancelled() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(|_, _| {
            std::future::pending::<std::io::Result<tokio::net::TcpStream>>()
        });
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.state.set_broker_topic_alias_max(1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "previous/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();
        eventloop.clean();
        assert!(eventloop.reconnect_topic_aliases.is_some());

        let mut reconnect = Box::pin(eventloop.poll());
        assert!(futures_util::FutureExt::now_or_never(reconnect.as_mut()).is_none());
        drop(reconnect);

        assert!(eventloop.reconnect_topic_aliases.is_none());
        assert!(eventloop.network.is_none());
    }

    #[tokio::test]
    async fn external_alias_snapshot_is_released_when_reconnect_fails() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(|_, _| async {
            Err::<tokio::net::TcpStream, _>(std::io::Error::other("connection failed"))
        });
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.state.set_broker_topic_alias_max(1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish_with_alias(
                "previous/topic",
                QoS::AtMostOnce,
                1,
            )))
            .unwrap();
        eventloop.clean();
        assert!(eventloop.reconnect_topic_aliases.is_some());

        assert!(eventloop.poll().await.is_err());

        assert!(eventloop.reconnect_topic_aliases.is_none());
    }

    #[test]
    #[allow(deprecated)]
    fn reconnect_boundary_repairs_topic_aliases_admitted_after_cleanup() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("previous/topic", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        eventloop.clean();
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::PingReq));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("fresh/topic", QoS::AtLeastOnce, 2),
            )));
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 2),
            )))
            .unwrap();
        let (notice_tx, notice) = PublishNoticeTx::new();
        request_tx
            .send(RequestEnvelope::tracked_publish(
                publish_with_alias("", QoS::AtLeastOnce, 3),
                notice_tx,
            ))
            .unwrap();

        eventloop.prepare_pending_topic_aliases_for_reconnect();

        assert!(eventloop.reconnect_topic_aliases.is_none());
        assert_eq!(eventloop.pending_len(), 5);
        match eventloop
            .pending
            .pop_front()
            .map(|envelope| envelope.request)
        {
            Some(Request::Publish(publish)) => {
                assert_eq!(publish.topic, Bytes::from_static(b"previous/topic"));
                assert_eq!(
                    publish
                        .properties
                        .as_ref()
                        .and_then(|properties| properties.topic_alias),
                    None
                );
            }
            request => panic!("expected replay-safe publish, got {request:?}"),
        }
        assert!(matches!(
            eventloop
                .pending
                .pop_front()
                .map(|envelope| envelope.request),
            Some(Request::PingReq)
        ));
        for expected_topic in ["fresh/topic", "previous/topic", "fresh/topic"] {
            match eventloop
                .pending
                .pop_front()
                .map(|envelope| envelope.request)
            {
                Some(Request::Publish(publish)) => {
                    assert_eq!(
                        publish.topic,
                        Bytes::copy_from_slice(expected_topic.as_bytes())
                    );
                    assert_eq!(
                        publish
                            .properties
                            .as_ref()
                            .and_then(|properties| properties.topic_alias),
                        None
                    );
                }
                request => panic!("expected replay-safe publish, got {request:?}"),
            }
        }
        assert!(eventloop.requests_rx.is_empty());
        assert_eq!(
            notice.wait().unwrap_err(),
            PublishNoticeError::TopicAliasReplayUnavailable(3)
        );
    }

    #[test]
    #[allow(deprecated)]
    fn reconnect_alias_repair_applies_rebindings_after_earlier_alias_only_publishes() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 3);
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("topic/a", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        eventloop.clean();

        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("topic/b", QoS::AtLeastOnce, 1),
            )))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::Publish(
                publish_with_alias("", QoS::AtLeastOnce, 1),
            )))
            .unwrap();

        eventloop.prepare_pending_topic_aliases_for_reconnect();

        let topics: Vec<_> = eventloop
            .pending
            .drain(..)
            .map(|envelope| match envelope.request {
                Request::Publish(publish) => {
                    assert_eq!(
                        publish
                            .properties
                            .as_ref()
                            .and_then(|properties| properties.topic_alias),
                        None
                    );
                    publish.topic
                }
                request => panic!("expected replay-safe publish, got {request:?}"),
            })
            .collect();
        assert_eq!(
            topics,
            [
                Bytes::from_static(b"topic/a"),
                Bytes::from_static(b"topic/a"),
                Bytes::from_static(b"topic/b"),
                Bytes::from_static(b"topic/b"),
            ]
        );
    }

    #[test]
    fn clean_preserves_surviving_pending_order_when_alias_replay_is_filtered() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 2);
        push_pending(&mut eventloop, Request::PingReq);
        let (notice_tx, notice) = PublishNoticeTx::new();
        request_tx
            .send(RequestEnvelope::tracked_publish(
                publish_with_alias("", QoS::AtLeastOnce, 6),
                notice_tx,
            ))
            .unwrap();
        request_tx
            .send(RequestEnvelope::plain(Request::PingResp))
            .unwrap();

        eventloop.clean();

        assert_eq!(
            notice.wait().unwrap_err(),
            PublishNoticeError::TopicAliasReplayUnavailable(6)
        );
        assert_eq!(eventloop.pending_len(), 2);
        assert!(matches!(
            eventloop
                .pending
                .pop_front()
                .map(|envelope| envelope.request),
            Some(Request::PingReq)
        ));
        assert!(matches!(
            eventloop
                .pending
                .pop_front()
                .map(|envelope| envelope.request),
            Some(Request::PingResp)
        ));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn network_connect_rejects_unix_broker_with_tcp_transport() {
        let mut options = MqttOptions::new("test-client", crate::Broker::unix("/tmp/mqtt.sock"));
        options.set_transport(Transport::tcp());

        match network_connect(&options, options.network_options()).await {
            Err(ConnectionError::BrokerTransportMismatch) => {}
            Err(err) => panic!("unexpected error: {err:?}"),
            Ok(_) => panic!("mismatched broker and transport should fail"),
        }
    }

    #[tokio::test]
    #[cfg(feature = "websocket")]
    async fn network_connect_rejects_tcp_broker_with_websocket_transport() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_transport(Transport::Ws);

        match network_connect(&options, options.network_options()).await {
            Err(ConnectionError::BrokerTransportMismatch) => {}
            Err(err) => panic!("unexpected error: {err:?}"),
            Ok(_) => panic!("mismatched broker and transport should fail"),
        }
    }

    #[tokio::test]
    #[cfg(feature = "websocket")]
    async fn network_connect_rejects_websocket_broker_with_tcp_transport() {
        let broker = crate::Broker::websocket("ws://localhost:9001/mqtt").unwrap();
        let mut options = MqttOptions::new("test-client", broker);
        options.set_transport(Transport::tcp());

        match network_connect(&options, options.network_options()).await {
            Err(ConnectionError::BrokerTransportMismatch) => {}
            Err(err) => panic!("unexpected error: {err:?}"),
            Ok(_) => panic!("mismatched broker and transport should fail"),
        }
    }

    #[tokio::test]
    async fn async_client_path_reports_requests_done_after_pending_drain() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        push_pending(&mut eventloop, Request::PingReq);
        drop(request_tx);

        let request = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            request,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            request,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        let err = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ConnectionError::RequestsDone));
    }

    #[tokio::test]
    async fn next_request_is_cancellation_safe_for_pending_queue() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        push_pending(&mut eventloop, Request::PingReq);

        let delayed = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::from_millis(50),
            None,
        );
        let timed_out = time::timeout(Duration::from_millis(5), delayed).await;

        assert!(timed_out.is_err());
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::PingReq)
        ));
    }

    #[tokio::test]
    async fn try_next_request_applies_pending_throttle_for_followup_pending_item() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 2);
        push_pending(&mut eventloop, Request::PingReq);
        push_pending(&mut eventloop, Request::PingResp);

        let first = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        let delayed = EventLoop::try_next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::from_millis(50),
            None,
        );
        assert!(delayed.is_none());
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::PingResp)
        ));
    }

    #[tokio::test]
    async fn try_next_request_does_not_throttle_when_pending_queue_is_empty() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        request_tx
            .send_async(RequestEnvelope::plain(Request::PingReq))
            .await
            .unwrap();

        let received = EventLoop::try_next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::from_secs(1),
            None,
        );

        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            received,
            Some(RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            })
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            received,
            Some(RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn rendezvous_readiness_notifies_once_per_receive_registration() {
        use futures_util::FutureExt;
        let admission = ManagedPublishAdmission::new();
        let (tx, rx) = bounded(0);
        let mut pending = VecDeque::new();
        let mut pending_wait_started = None;
        let progress = admission.waiter();
        let mut receive = Box::pin(EventLoop::next_request(
            &mut pending,
            &mut pending_wait_started,
            &rx,
            Duration::ZERO,
            Some(&admission),
        ));
        assert!(receive.as_mut().now_or_never().is_none());
        assert!(progress.wait_async().now_or_never().is_some());
        let progress = admission.waiter();
        assert!(receive.as_mut().now_or_never().is_none());
        assert!(progress.wait_async().now_or_never().is_none());
        drop(receive);
        assert!(
            EventLoop::next_request(
                &mut pending,
                &mut pending_wait_started,
                &rx,
                Duration::ZERO,
                Some(&admission)
            )
            .now_or_never()
            .is_none()
        );
        assert!(progress.wait_async().now_or_never().is_some());
        drop(tx);
    }

    #[tokio::test]
    async fn request_channel_dequeue_wakes_capacity_waiter_before_select_returns() {
        let admission = ManagedPublishAdmission::new();
        admission.install_connack(&build_connack_with_receive_max(1));
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx, _control_tx, _immediate_tx) =
            EventLoop::new_for_async_client_with_capacity_and_admission(
                options,
                RequestChannelCapacity::Bounded(1),
                Some(Arc::clone(&admission)),
            );
        let (network, peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(network, Some(1024)));
        eventloop.state.max_outgoing_inflight = 0;
        request_tx
            .try_send(RequestEnvelope::plain(Request::Publish(Publish::new(
                "blocked/publish",
                QoS::AtLeastOnce,
                Bytes::from_static(b"payload"),
                None,
            ))))
            .expect("request should fill the bounded channel");
        let capacity = admission.waiter();

        let poll = tokio::spawn(async move { eventloop.poll().await });
        tokio::time::timeout(Duration::from_secs(1), capacity.wait_async())
            .await
            .expect("dequeueing should wake capacity waiters while select remains active");
        assert!(
            !poll.is_finished(),
            "the idle network and blocked scheduler should keep select active"
        );

        poll.abort();
        assert!(poll.await.unwrap_err().is_cancelled());
        drop(peer);
    }

    #[tokio::test]
    async fn strict_admission_observes_automatically_assigned_topic_aliases() {
        for policy in [TopicAliasPolicy::Monotonic, TopicAliasPolicy::Lru] {
            let mut options = MqttOptions::new("test-client", "localhost");
            options.set_topic_alias_policy(policy);
            let admission = ManagedPublishAdmission::new();
            let mut connack = build_connack_with_receive_max(1);
            connack
                .properties
                .as_mut()
                .expect("test CONNACK has properties")
                .topic_alias_max = Some(1);
            admission.install_connack(&connack);

            let (mut eventloop, _request_tx, _control_tx, _immediate_tx) =
                EventLoop::new_for_async_client_with_capacity_and_admission(
                    options,
                    RequestChannelCapacity::Bounded(1),
                    Some(Arc::clone(&admission)),
                );
            eventloop.state.set_broker_topic_alias_max(1);
            let (network, _peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(network, Some(1024)));

            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain(Request::Publish(Publish::new(
                        "automatic/topic",
                        QoS::AtMostOnce,
                        Bytes::new(),
                        None,
                    ))),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .expect("automatic alias publish should be processed");

            let alias_only = publish_with_alias("", QoS::AtMostOnce, 1);
            let admission_result = admission
                .try_admit(&alias_only, || Ok::<_, ()>(()))
                .expect("the automatic alias should be known to strict admission");
            assert!(
                admission_result.is_ok(),
                "{policy:?} mappings must be visible to strict admission"
            );
        }
    }

    #[tokio::test]
    async fn next_request_prioritizes_pending_over_channel_messages() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 2);
        push_pending(&mut eventloop, Request::PingReq);
        request_tx
            .send_async(RequestEnvelope::plain(Request::PingReq))
            .await
            .unwrap();

        let first = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        assert!(eventloop.pending.is_empty());

        let second = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            second,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            second,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn next_request_preserves_fifo_order_for_plain_and_tracked_requests() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
        let (notice_tx, _notice) = PublishNoticeTx::new();
        let tracked_publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtLeastOnce,
            "payload",
            None,
        );

        request_tx
            .send_async(RequestEnvelope::plain(Request::PingReq))
            .await
            .unwrap();
        request_tx
            .send_async(RequestEnvelope::tracked_publish(
                tracked_publish.clone(),
                notice_tx,
            ))
            .await
            .unwrap();
        request_tx
            .send_async(RequestEnvelope::plain(Request::PingResp))
            .await
            .unwrap();

        let first = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            first,
            RequestEnvelope {
                request: Request::PingReq,
                notice: None,
                replay: false,
                ..
            }
        ));

        let second = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            second,
            RequestEnvelope { request: Request::Publish(publish), notice: Some(_), replay: false, .. } if publish == tracked_publish
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            second,
            RequestEnvelope { request: Request::Publish(publish), notice: Some(_), replay: false, .. } if publish == tracked_publish
        ));

        let third = EventLoop::next_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            &eventloop.requests_rx,
            Duration::ZERO,
            None,
        )
        .await
        .unwrap();
        #[cfg(not(feature = "ordered-shutdown"))]
        assert!(matches!(
            third,
            RequestEnvelope {
                request: Request::PingResp,
                notice: None,
                replay: false,
                ..
            }
        ));

        #[cfg(feature = "ordered-shutdown")]
        assert!(matches!(
            third,
            RequestEnvelope {
                request: Request::PingResp,
                notice: None,
                replay: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn tracked_qos0_notice_reports_not_flushed_on_first_write_failure() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
        let (client, _peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        network.set_max_outgoing_size(Some(16));
        eventloop.network = Some(network);

        let (notice_tx, notice) = PublishNoticeTx::new();
        let publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtMostOnce,
            vec![1; 128],
            None,
        );
        request_tx
            .send_async(RequestEnvelope::tracked_publish(publish, notice_tx))
            .await
            .unwrap();

        let err = eventloop.select().await.unwrap_err();
        assert!(matches!(err, ConnectionError::MqttState(_)));
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Qos0NotFlushed
        );
    }

    #[tokio::test]
    async fn tracked_qos0_notices_report_not_flushed_on_batched_write_failure() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_max_request_batch(2);
        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 4);
        let (client, _peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        network.set_max_outgoing_size(Some(80));
        eventloop.network = Some(network);

        let small_publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtMostOnce,
            vec![1],
            None,
        );
        let large_publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtMostOnce,
            vec![2; 256],
            None,
        );

        let (first_notice_tx, first_notice) = PublishNoticeTx::new();
        request_tx
            .send_async(RequestEnvelope::tracked_publish(
                small_publish,
                first_notice_tx,
            ))
            .await
            .unwrap();

        let (second_notice_tx, second_notice) = PublishNoticeTx::new();
        request_tx
            .send_async(RequestEnvelope::tracked_publish(
                large_publish,
                second_notice_tx,
            ))
            .await
            .unwrap();

        let err = eventloop.select().await.unwrap_err();
        assert!(matches!(err, ConnectionError::MqttState(_)));
        assert_eq!(
            first_notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Qos0NotFlushed
        );
        assert_eq!(
            second_notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Qos0NotFlushed
        );
    }

    #[tokio::test]
    async fn drain_pending_as_failed_drains_all_and_returns_count() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (notice_tx, notice) = PublishNoticeTx::new();
        let publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtLeastOnce,
            "payload",
            None,
        );
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(publish, notice_tx));
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::PingReq));

        let drained = eventloop.drain_pending_as_failed(NoticeFailureReason::SessionReset);

        assert_eq!(drained, 2);
        assert!(eventloop.pending.is_empty());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::SessionReset
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pending_only_drain_preserves_buffered_publishes_in_a_control_snapshot() {
        let mut options = MqttOptions::new("pending-only-drain", "localhost");
        options
            .set_keep_alive(0)
            .set_pending_throttle(Duration::from_secs(5));
        let (client, mut eventloop) = crate::AsyncClient::builder(options).capacity(4).build();
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::Publish(publish(
                QoS::AtMostOnce,
            ))));
        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, Some(1024)));
        let notice = client
            .try_publish_tracked(
                "buffered",
                vec![1],
                crate::PublishOptions::new(QoS::AtLeastOnce),
            )
            .unwrap();
        client
            .try_disconnect_with(crate::DisconnectOptions::graceful())
            .unwrap();
        assert!(
            time::timeout(Duration::from_secs(1), eventloop.select())
                .await
                .is_err()
        );

        assert_eq!(eventloop.deferred_control_requests, 1);
        let pending_before = eventloop.pending_len();
        assert_eq!(pending_before, 2);
        assert_eq!(
            eventloop.drain_pending_as_failed(NoticeFailureReason::SessionReset),
            pending_before
        );
        assert!(eventloop.pending_is_empty());
        assert_eq!(eventloop.deferred_control_requests, 0);
        assert_eq!(eventloop.requests_rx.len(), 1);
        assert!(matches!(
            eventloop.select().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(1))
        ));
        peer.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap();
        assert!(matches!(
            eventloop.select().await.unwrap(),
            Event::Incoming(Packet::PubAck(ack)) if ack.pkid == 1
        ));
        notice.wait_completion_async().await.unwrap();
    }

    #[tokio::test]
    async fn drain_pending_as_failed_reports_session_reset_for_tracked_notices() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (publish_notice_tx, publish_notice) = PublishNoticeTx::new();
        let publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtLeastOnce,
            "payload",
            None,
        );
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(publish, publish_notice_tx));

        let (request_notice_tx, request_notice) = SubscribeNoticeTx::new();
        let subscribe = Subscribe::new(
            SubscribeFilter::new("hello/world", crate::mqttbytes::QoS::AtMostOnce),
            None,
        );
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_subscribe(
                subscribe,
                request_notice_tx,
            ));

        eventloop.drain_pending_as_failed(NoticeFailureReason::SessionReset);

        assert_eq!(
            publish_notice.wait_async().await.unwrap_err(),
            PublishNoticeError::SessionReset
        );
        assert_eq!(
            request_notice.wait_async().await.unwrap_err(),
            crate::SubscribeNoticeError::SessionReset
        );
    }

    #[tokio::test]
    async fn reset_session_state_reports_session_reset_for_pending_tracked_notice() {
        let options = MqttOptions::new("test-client", "localhost");
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (notice_tx, notice) = PublishNoticeTx::new();
        let publish = Publish::new(
            "hello/world",
            crate::mqttbytes::QoS::AtLeastOnce,
            "payload",
            None,
        );
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(publish, notice_tx));

        eventloop.reset_session_state();

        assert!(eventloop.pending.is_empty());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::SessionReset
        );
    }

    #[tokio::test]
    async fn reset_session_state_fails_active_tracked_reauth_notice() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (notice_tx, notice) = AuthNoticeTx::new();

        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(notice_tx)),
            )
            .unwrap();

        eventloop.reset_session_state();

        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::SessionReset
        );
        assert!(eventloop.state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Failed {
                    kind: crate::AuthExchangeKind::Reauthentication,
                    reason: crate::AuthFailureReason::SessionReset,
                    ..
                })
            )
        }));
        eventloop
            .state
            .handle_outgoing_packet(Request::Auth(Auth::new(
                AuthReasonCode::ReAuthenticate,
                None,
            )))
            .unwrap();
    }

    #[tokio::test]
    async fn reset_session_state_does_not_fail_initial_auth_exchange() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some("test-method".to_owned()));
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        eventloop
            .state
            .begin_authentication_connect(Some("test-method".to_owned()))
            .unwrap();
        eventloop.reset_session_state();

        assert!(!eventloop.state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Failed {
                    kind: crate::AuthExchangeKind::InitialConnect,
                    ..
                })
            )
        }));
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_authentication_method(
                Some("test-method"),
            )))
            .unwrap();
        assert!(eventloop.state.events.iter().any(|event| {
            matches!(
                event,
                Event::Auth(crate::AuthEvent::Succeeded {
                    kind: crate::AuthExchangeKind::InitialConnect,
                    ..
                })
            )
        }));
    }

    #[test]
    fn connack_reconcile_rejects_clean_start_even_with_allow_broker_only_policy() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .protocol_compatibility_mut()
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        assert!(matches!(
            eventloop.reconcile_connack_session(true),
            Err(ConnectionError::SessionStateMismatch {
                clean_start: true,
                session_present: true
            })
        ));
        assert!(eventloop.diagnostics().session.connack.is_none());
        assert!(!eventloop.broker_only_session_resume);
    }

    #[test]
    fn connack_reconcile_rejects_clean_start_with_session_present() {
        let mut eventloop = build_eventloop_with_pending(true);
        mark_local_session(&mut eventloop);

        let err = eventloop.reconcile_connack_session(true).unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::SessionStateMismatch {
                clean_start: true,
                session_present: true
            }
        ));
        assert_eq!(eventloop.pending_len(), 1);
    }

    #[test]
    fn connack_reconcile_rejects_session_present_without_local_state() {
        let mut eventloop = build_eventloop(false);

        let err = eventloop.reconcile_connack_session(true).unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::SessionStateMismatch {
                clean_start: false,
                session_present: true
            }
        ));
    }

    #[test]
    fn connack_reconcile_allows_broker_session_present_without_local_state_when_opted_in() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        eventloop.reconcile_connack_session(true).unwrap();

        assert!(eventloop.pending_is_empty());
        assert!(eventloop.broker_only_session_resume);
        assert!(eventloop.session.installed().is_none());
    }

    #[tokio::test]
    async fn broker_only_session_resume_rejects_outbound_packet_id_allocation() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.reconcile_connack_session(true).unwrap();

        let (publish_tx, publish_notice) = PublishNoticeTx::new();
        let (subscribe_tx, subscribe_notice) = SubscribeNoticeTx::new();
        let (unsubscribe_tx, unsubscribe_notice) = UnsubscribeNoticeTx::new();
        let requests = [
            (
                Request::Publish(publish(QoS::AtLeastOnce)),
                Some(TrackedNoticeTx::Publish(publish_tx)),
            ),
            (
                Request::Subscribe(subscribe()),
                Some(TrackedNoticeTx::Subscribe(subscribe_tx)),
            ),
            (
                Request::Unsubscribe(Unsubscribe::new("hello/world", None)),
                Some(TrackedNoticeTx::Unsubscribe(unsubscribe_tx)),
            ),
            (Request::Publish(publish(QoS::ExactlyOnce)), None),
        ];

        #[cfg(not(feature = "ordered-shutdown"))]
        for (request, notice) in requests {
            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            let keep_batching = eventloop
                .handle_request_internal(
                    RequestEnvelope {
                        request,
                        notice,
                        replay: false,
                        replay_delay: ReplayDelay::Apply,
                    },
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            assert_eq!(keep_batching, BatchControl::Continue);
            assert!(!should_flush);
            assert!(qos0_notices.is_empty());
        }

        #[cfg(feature = "ordered-shutdown")]
        for (request, notice) in requests {
            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;
            let keep_batching = eventloop
                .handle_request_internal(
                    RequestEnvelope {
                        request,
                        notice,
                        replay: false,
                        replay_delay: ReplayDelay::Apply,
                        meta: crate::disconnect::RequestMeta::new(),
                    },
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            assert_eq!(keep_batching, BatchControl::Continue);
            assert!(!should_flush);
            assert!(qos0_notices.is_empty());
        }

        assert_eq!(
            publish_notice.wait_async().await.unwrap_err(),
            PublishNoticeError::BrokerOnlySessionResume
        );
        assert_eq!(
            subscribe_notice.wait_async().await.unwrap_err(),
            SubscribeNoticeError::BrokerOnlySessionResume
        );
        assert_eq!(
            unsubscribe_notice.wait_async().await.unwrap_err(),
            UnsubscribeNoticeError::BrokerOnlySessionResume
        );
        assert!(eventloop.broker_only_session_resume);
    }

    #[tokio::test]
    async fn broker_only_session_resume_rejection_releases_replay_packet_identifier() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.reconcile_connack_session(true).unwrap();
        let mut subscribe = subscribe();
        subscribe.pkid = 7;
        eventloop.state.outbound_pkid_in_use.insert(7);
        eventloop.state.outbound_pkid_count = 1;

        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;
        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain_replay(Request::Subscribe(subscribe)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(!eventloop.state.outbound_pkid_in_use.contains(7));
        assert_eq!(eventloop.state.outbound_pkid_count, 0);
    }

    #[tokio::test]
    async fn unsupported_retained_publish_is_rejected_without_dropping_connection() {
        let mut eventloop = build_eventloop(true);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_retain_available(0)))
            .unwrap();
        eventloop.state.events.clear();

        let (notice_tx, notice) = PublishNoticeTx::new();
        let mut retained = publish(QoS::AtLeastOnce);
        retained.retain = true;
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope {
                    request: Request::Publish(retained),
                    notice: Some(TrackedNoticeTx::Publish(notice_tx)),
                    replay: false,
                    replay_delay: ReplayDelay::Apply,
                    #[cfg(feature = "ordered-shutdown")]
                    meta: crate::disconnect::RequestMeta::new(),
                },
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(!should_flush);
        assert!(qos0_notices.is_empty());
        assert!(eventloop.network.is_some());
        assert!(eventloop.state.events.is_empty());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::RetainNotSupported
        );

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::Publish(publish(QoS::AtMostOnce))),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(should_flush);
        assert!(eventloop.network.is_some());
        assert!(matches!(
            eventloop.state.events.back(),
            Some(Event::Outgoing(Outgoing::Publish(0)))
        ));
    }

    #[tokio::test]
    async fn unsupported_retained_replay_releases_reserved_packet_identifier() {
        let mut eventloop = build_eventloop(true);
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_retain_available(0)))
            .unwrap();
        eventloop.state.events.clear();
        let mut retained = publish(QoS::AtLeastOnce);
        retained.pkid = 7;
        retained.retain = true;
        eventloop.state.outbound_pkid_in_use.insert(7);
        eventloop.state.outbound_pkid_count = 1;

        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;
        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain_replay(Request::Publish(retained)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(!eventloop.state.outbound_pkid_in_use.contains(7));
        assert_eq!(eventloop.state.outbound_pkid_count, 0);
    }

    #[tokio::test]
    async fn unsupported_publish_qos_is_tracked_locally_without_dropping_connection() {
        let mut eventloop = build_eventloop(true);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_capabilities(
                Some(0),
                None,
                None,
                None,
            )))
            .unwrap();
        eventloop.state.events.clear();
        let (notice_tx, notice) = PublishNoticeTx::new();
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::tracked_publish(publish(QoS::AtLeastOnce), notice_tx),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(!should_flush);
        assert!(eventloop.network.is_some());
        assert!(eventloop.state.events.is_empty());
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::QoSNotSupported {
                requested: QoS::AtLeastOnce,
                maximum: QoS::AtMostOnce,
            }
        );

        eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::Publish(publish(QoS::AtMostOnce))),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();
        assert!(should_flush);
        assert!(matches!(
            eventloop.state.events.back(),
            Some(Event::Outgoing(Outgoing::Publish(0)))
        ));
    }

    #[tokio::test]
    async fn unsupported_publish_qos_replay_releases_reserved_packet_identifier() {
        let mut eventloop = build_eventloop(true);
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_capabilities(
                Some(0),
                None,
                None,
                None,
            )))
            .unwrap();
        let mut replay = publish(QoS::AtLeastOnce);
        replay.pkid = 7;
        eventloop.state.outbound_pkid_in_use.insert(7);
        eventloop.state.outbound_pkid_count = 1;
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        eventloop
            .handle_request_internal(
                RequestEnvelope::plain_replay(Request::Publish(replay)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert!(!eventloop.state.outbound_pkid_in_use.contains(7));
        assert_eq!(eventloop.state.outbound_pkid_count, 0);
    }

    #[tokio::test]
    async fn unsupported_subscribe_capabilities_complete_tracked_notices_locally() {
        for capability in 0..3 {
            let connack = match capability {
                0 => build_connack_with_capabilities(None, Some(0), None, None),
                1 => build_connack_with_capabilities(None, None, Some(0), None),
                2 => build_connack_with_capabilities(None, None, None, Some(0)),
                _ => unreachable!(),
            };
            let unsupported_subscribe = match capability {
                0 => Subscribe::new(SubscribeFilter::new("hello/+", QoS::AtMostOnce), None),
                1 => Subscribe::new(
                    SubscribeFilter::new("hello/world", QoS::AtMostOnce),
                    Some(SubscribeProperties {
                        id: Some(1),
                        user_properties: vec![],
                    }),
                ),
                2 => Subscribe::new(
                    SubscribeFilter::new("$share/workers/hello/world", QoS::AtMostOnce),
                    None,
                ),
                _ => unreachable!(),
            };
            let mut eventloop = build_eventloop(true);
            let (client, _peer) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(client, Some(1024)));
            eventloop
                .state
                .handle_incoming_packet(Incoming::ConnAck(connack))
                .unwrap();
            eventloop.state.events.clear();
            let (notice_tx, notice) = SubscribeNoticeTx::new();
            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;

            let keep_batching = eventloop
                .handle_request_internal(
                    RequestEnvelope::tracked_subscribe(unsupported_subscribe, notice_tx),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            assert_eq!(keep_batching, BatchControl::Continue);
            assert!(!should_flush);
            assert!(eventloop.network.is_some());
            assert!(eventloop.state.events.is_empty());
            let error = notice.wait_async().await.unwrap_err();
            assert!(match capability {
                0 => matches!(
                    error,
                    SubscribeNoticeError::WildcardSubscriptionNotSupported
                ),
                1 => matches!(
                    error,
                    SubscribeNoticeError::SubscriptionIdentifiersNotSupported
                ),
                2 => matches!(error, SubscribeNoticeError::SharedSubscriptionNotSupported),
                _ => unreachable!(),
            });

            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain(Request::Subscribe(subscribe())),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();
            assert!(should_flush);
            assert!(matches!(
                eventloop.state.events.back(),
                Some(Event::Outgoing(Outgoing::Subscribe(_)))
            ));
        }
    }

    #[tokio::test]
    async fn unsupported_subscribe_replays_release_reserved_packet_identifiers() {
        for capability in 0..3 {
            let connack = match capability {
                0 => build_connack_with_capabilities(None, Some(0), None, None),
                1 => build_connack_with_capabilities(None, None, Some(0), None),
                2 => build_connack_with_capabilities(None, None, None, Some(0)),
                _ => unreachable!(),
            };
            let mut subscribe = match capability {
                0 => Subscribe::new(SubscribeFilter::new("hello/#", QoS::AtMostOnce), None),
                1 => Subscribe::new(
                    SubscribeFilter::new("hello/world", QoS::AtMostOnce),
                    Some(SubscribeProperties {
                        id: Some(1),
                        user_properties: vec![],
                    }),
                ),
                2 => Subscribe::new(
                    SubscribeFilter::new("$share/workers/hello/world", QoS::AtMostOnce),
                    None,
                ),
                _ => unreachable!(),
            };
            subscribe.pkid = 7;
            let mut eventloop = build_eventloop(true);
            eventloop
                .state
                .handle_incoming_packet(Incoming::ConnAck(connack))
                .unwrap();
            eventloop.state.outbound_pkid_in_use.insert(7);
            eventloop.state.outbound_pkid_count = 1;
            let mut should_flush = false;
            let mut qos0_notices = Vec::new();
            let mut checkpoint_action = SessionCheckpointAction::Save;

            eventloop
                .handle_request_internal(
                    RequestEnvelope::plain_replay(Request::Subscribe(subscribe)),
                    &mut should_flush,
                    &mut qos0_notices,
                    &mut checkpoint_action,
                )
                .await
                .unwrap();

            assert!(!eventloop.state.outbound_pkid_in_use.contains(7));
            assert_eq!(eventloop.state.outbound_pkid_count, 0);
        }
    }

    #[test]
    fn connack_reconcile_clears_broker_only_resume_on_new_session() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.reconcile_connack_session(true).unwrap();

        eventloop.reconcile_connack_session(false).unwrap();

        assert!(!eventloop.broker_only_session_resume);
    }

    #[test]
    fn connack_reconcile_resets_pending_when_clean_start_gets_new_session() {
        let mut eventloop = build_eventloop_with_pending(true);

        eventloop.reconcile_connack_session(false).unwrap();

        assert!(eventloop.pending_is_empty());
    }

    #[test]
    fn connack_reconcile_resets_pending_when_resumed_session_is_missing() {
        let mut eventloop = build_eventloop_with_pending(false);

        eventloop.reconcile_connack_session(false).unwrap();

        assert!(eventloop.pending_is_empty());
    }

    #[tokio::test]
    async fn fresh_connack_clear_marks_session_store_loaded_after_reset() {
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(SuccessfulSessionStore);
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;

        eventloop.reconcile_connack_session(false).unwrap();
        assert!(!eventloop.session_store.loaded);

        eventloop.clear_persisted_session().await.unwrap();

        assert!(eventloop.session_store.loaded);
    }

    #[tokio::test]
    async fn fresh_connack_clear_failure_blocks_stale_store_reload() {
        let store = ClearFailingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();
        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;
        eventloop.reconcile_connack_session(false).unwrap();

        let err = eventloop
            .clear_persisted_session_or_block_reload()
            .await
            .unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        assert!(eventloop.session_store.clear_pending(&eventloop.options));
        assert_eq!(store.load_count(), 0);

        assert!(matches!(
            eventloop.load_persisted_session_if_needed().await,
            Err(ConnectionError::SessionStore(_))
        ));
        assert!(eventloop.session_store.clear_pending(&eventloop.options));
        assert!(eventloop.pending_is_empty());
        assert_eq!(store.load_count(), 0);
    }

    #[test]
    fn connack_reconcile_keeps_pending_when_resumed_session_exists() {
        let mut eventloop = build_eventloop_with_pending(false);
        mark_local_session(&mut eventloop);

        eventloop.reconcile_connack_session(true).unwrap();

        assert_eq!(eventloop.pending_len(), 1);
    }

    #[tokio::test]
    async fn persist_session_includes_queued_replay_requests() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let mut replay_subscribe = subscribe();
        replay_subscribe.pkid = 7;
        let mut fresh_subscribe = subscribe();
        fresh_subscribe.pkid = 8;

        eventloop
            .queued
            .push_back(RequestEnvelope::plain_replay(Request::Subscribe(
                replay_subscribe,
            )));
        eventloop
            .queued
            .push_back(RequestEnvelope::plain(Request::Subscribe(fresh_subscribe)));

        eventloop.persisted_session_save().save().await.unwrap();

        let session = store.current().expect("session should be saved");
        assert_eq!(session.replay.len(), 1);
        assert!(matches!(
            &session.replay[0],
            crate::PersistedRequest::Subscribe(subscribe) if subscribe.pkid == 7
        ));
    }

    #[tokio::test]
    async fn connack_session_expiry_override_is_effective_without_replacing_configuration() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let mut connack = build_connack_with_receive_max(10);
        connack.properties.as_mut().unwrap().session_expiry_interval = Some(300);

        eventloop.apply_connack_session_expiry_interval(&connack);
        eventloop.save_persisted_session().await.unwrap();

        assert_eq!(eventloop.options.session_expiry_interval(), Some(60));
        assert_eq!(eventloop.effective_session_expiry_interval, Some(300));
        assert_eq!(store.current().unwrap().session_expiry_interval, Some(300));
    }

    #[tokio::test]
    async fn persist_session_includes_pending_replay_requests_only() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let mut replay_subscribe = subscribe();
        replay_subscribe.pkid = 7;
        let mut fresh_subscribe = subscribe();
        fresh_subscribe.pkid = 8;

        eventloop
            .pending
            .push_back(RequestEnvelope::plain_replay(Request::Subscribe(
                replay_subscribe,
            )));
        eventloop
            .pending
            .push_back(RequestEnvelope::plain(Request::Subscribe(fresh_subscribe)));

        eventloop.persisted_session_save().save().await.unwrap();

        let session = store.current().expect("session should be saved");
        assert_eq!(session.replay.len(), 1);
        assert!(matches!(
            &session.replay[0],
            crate::PersistedRequest::Subscribe(subscribe) if subscribe.pkid == 7
        ));
    }

    #[tokio::test]
    async fn persist_session_excludes_pending_collision_retry_after_clean() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        fill_publish_window(&mut eventloop);
        let mut collision = Publish::new("collision/topic", QoS::AtLeastOnce, "collision", None);
        collision.pkid = 1;
        eventloop.state.collision = Some(collision);

        eventloop.clean();
        eventloop.persisted_session_save().save().await.unwrap();

        let session = store.current().expect("session should be saved");
        let publishes: Vec<_> = session
            .replay
            .iter()
            .filter_map(|request| match request {
                crate::PersistedRequest::Publish(publish) => Some(publish),
                _ => None,
            })
            .collect();
        assert_eq!(publishes.len(), 1);
        assert_eq!(publishes[0].pkid, 1);
        assert_eq!(publishes[0].topic, b"hello/world");
    }

    #[tokio::test]
    async fn successful_persisted_session_save_clears_pending_store_invalidation() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        eventloop.reset_session_state();
        assert!(eventloop.session_store.clear_pending(&eventloop.options));

        let mut subscribe = subscribe();
        subscribe.pkid = 7;
        eventloop
            .queued
            .push_back(RequestEnvelope::plain_replay(Request::Subscribe(subscribe)));

        eventloop.save_persisted_session().await.unwrap();

        assert!(!eventloop.session_store.clear_pending(&eventloop.options));
        assert!(store.current().is_some());

        eventloop.queued.clear();
        eventloop.session_store.loaded = false;
        eventloop.load_persisted_session_if_needed().await.unwrap();

        assert!(store.current().is_some());
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::Subscribe(subscribe)) if subscribe.pkid == 7
        ));
    }

    #[tokio::test]
    async fn reset_session_state_clears_store_before_next_load() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        eventloop.reset_session_state();
        eventloop.load_persisted_session_if_needed().await.unwrap();

        assert!(eventloop.pending_is_empty());
        assert!(store.current().is_none());
        assert!(eventloop.session_store.loaded);
    }

    /// MQTT-3.1.2-4: with Clean Start=1 the Client MUST discard any existing session;
    /// nothing from a persisted session is loaded or replayed.
    #[tokio::test]
    async fn clean_start_does_not_load_or_replay_persisted_session() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        // Seed a replayable subscribe into the queued set so the persisted session's
        // replay list is non-empty before we save the checkpoint.
        let mut replay_subscribe = subscribe();
        replay_subscribe.pkid = 7;
        eventloop
            .queued
            .push_back(RequestEnvelope::plain_replay(Request::Subscribe(
                replay_subscribe,
            )));

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        // Drain the current session's queues so the assertions below isolate the load path.
        eventloop.queued.clear();
        assert!(eventloop.pending_is_empty());

        // Flip to a Clean Start=1 session: the persisted checkpoint still exists in the
        // store, so a load would have replayed it without the clean_start short-circuit.
        eventloop.options.set_clean_start(true);
        eventloop.load_persisted_session_if_needed().await.unwrap();

        assert!(eventloop.pending_is_empty());
        assert!(eventloop.session_store.loaded);
        assert!(store.current().is_some());
    }

    #[tokio::test]
    async fn graceful_disconnect_clears_store_when_effective_expiry_is_zero() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        eventloop.effective_session_expiry_interval = Some(0);
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            None,
        ));

        let event = eventloop.send_pending_disconnect().await.unwrap();

        assert_eq!(event, Event::Outgoing(Outgoing::Disconnect));
        assert!(store.current().is_none());
    }

    #[tokio::test]
    async fn disconnect_now_with_expiry_zero_clears_store_after_flush() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        let disconnect = Disconnect::new_with_properties(
            DisconnectReasonCode::NormalDisconnection,
            crate::mqttbytes::v5::DisconnectProperties {
                session_expiry_interval: Some(0),
                reason_string: None,
                user_properties: Vec::new(),
                server_reference: None,
            },
        );
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::DisconnectNow(disconnect)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Stop);
        assert!(should_flush);
        assert_eq!(
            checkpoint_action,
            SessionCheckpointAction::ApplySessionExpiry(Some(0))
        );
        assert!(store.current().is_some());

        eventloop
            .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await
            .unwrap();

        assert!(store.current().is_none());
    }

    #[tokio::test]
    async fn disconnect_now_records_session_expiry_override_after_flush() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        let disconnect = Disconnect::new_with_properties(
            DisconnectReasonCode::NormalDisconnection,
            crate::mqttbytes::v5::DisconnectProperties {
                session_expiry_interval: Some(300),
                reason_string: None,
                user_properties: Vec::new(),
                server_reference: None,
            },
        );
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::DisconnectNow(disconnect)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert!(should_flush);
        assert_eq!(
            checkpoint_action,
            SessionCheckpointAction::ApplySessionExpiry(Some(300))
        );
        assert!(store.current().is_none());

        eventloop
            .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await
            .unwrap();

        assert_eq!(store.current().unwrap().session_expiry_interval, Some(300));
        assert_eq!(eventloop.options.session_expiry_interval(), Some(60));
    }

    #[tokio::test]
    async fn disconnect_now_does_not_record_session_expiry_override_when_flush_fails() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.network = Some(Network::new(FlushFailingIo, Some(1024)));

        let disconnect = Disconnect::new_with_properties(
            DisconnectReasonCode::NormalDisconnection,
            crate::mqttbytes::v5::DisconnectProperties {
                session_expiry_interval: Some(300),
                reason_string: None,
                user_properties: Vec::new(),
                server_reference: None,
            },
        );
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;
        eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::DisconnectNow(disconnect)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        let err = eventloop
            .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            ConnectionError::MqttState(StateError::Deserialization(_))
        ));
        assert_eq!(store.current().unwrap().session_expiry_interval, Some(60));
    }

    #[tokio::test]
    async fn pending_disconnect_records_session_expiry_override_after_flush() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new_with_properties(
                DisconnectReasonCode::NormalDisconnection,
                crate::mqttbytes::v5::DisconnectProperties {
                    session_expiry_interval: Some(300),
                    reason_string: None,
                    user_properties: Vec::new(),
                    server_reference: None,
                },
            ),
            None,
        ));

        let event = eventloop.send_pending_disconnect().await.unwrap();

        assert_eq!(event, Event::Outgoing(Outgoing::Disconnect));
        assert_eq!(store.current().unwrap().session_expiry_interval, Some(300));
        assert_eq!(eventloop.options.session_expiry_interval(), Some(60));
    }

    #[tokio::test]
    async fn abrupt_connection_loss_clears_store_when_effective_expiry_is_zero() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.save_persisted_session().await.unwrap();
        assert!(store.current().is_some());

        eventloop.effective_session_expiry_interval = Some(0);
        eventloop.checkpoint_after_connection_loss().await.unwrap();

        assert!(store.current().is_none());
    }

    #[tokio::test]
    async fn disconnect_timeout_clears_store_when_effective_expiry_is_zero() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.save_persisted_session().await.unwrap();
        assert!(store.current().is_some());

        eventloop.effective_session_expiry_interval = Some(0);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();
        eventloop.state.events.clear();
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            Some(Duration::ZERO),
        ));

        let err = eventloop.poll().await.unwrap_err();

        assert!(matches!(err, ConnectionError::DisconnectTimeout));
        assert!(eventloop.disconnect_complete);
        assert!(store.current().is_none());
    }

    #[tokio::test]
    async fn disconnect_timeout_preserves_replay_checkpoint_when_expiry_is_nonzero() {
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let restore_options = options.clone();
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop
            .state
            .handle_outgoing_packet(Request::Publish(publish(QoS::AtLeastOnce)))
            .unwrap();
        // Model a previous connection loss: the complete PUBLISH now lives in a
        // replay envelope while MqttState retains its packet-id reservation.
        eventloop.clean();
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::Publish(publish)) if publish.pkid == 1
        ));
        assert!(!eventloop.state.outbound_requests_drained());

        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            Some(Duration::ZERO),
        ));

        let err = eventloop.poll().await.unwrap_err();

        assert!(matches!(err, ConnectionError::DisconnectTimeout));
        assert!(eventloop.pending_is_empty());
        let checkpoint = store.current().expect("timeout should save the session");
        assert!(matches!(
            checkpoint.replay.as_slice(),
            [crate::PersistedRequest::Publish(publish)]
                if publish.pkid == 1 && publish.payload == b"payload"
        ));

        let (mut restored, _request_tx) = EventLoop::new_for_async_client(restore_options, 1);
        restored.load_persisted_session_if_needed().await.unwrap();

        assert!(matches!(
            pending_front_request(&restored),
            Some(Request::Publish(publish))
                if publish.pkid == 1 && publish.payload.as_ref() == b"payload" && publish.dup
        ));
    }

    #[tokio::test]
    async fn failed_post_flush_save_retries_with_disconnect_expiry_override() {
        let store = TransientSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        let err = eventloop
            .flush_network_with_checkpoint_action(SessionCheckpointAction::ApplySessionExpiry(
                Some(300),
            ))
            .await
            .unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        assert_eq!(eventloop.effective_session_expiry_interval, Some(300));
        assert_eq!(store.current().unwrap().session_expiry_interval, Some(60));

        eventloop.checkpoint_after_connection_loss().await.unwrap();

        assert_eq!(store.current().unwrap().session_expiry_interval, Some(300));
    }

    #[tokio::test]
    async fn failed_post_flush_clear_retries_with_zero_disconnect_expiry() {
        let store = TransientSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        eventloop.save_persisted_session().await.unwrap();
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        let err = eventloop
            .flush_network_with_checkpoint_action(SessionCheckpointAction::ApplySessionExpiry(
                Some(0),
            ))
            .await
            .unwrap_err();

        assert!(matches!(err, ConnectionError::SessionStore(_)));
        assert_eq!(eventloop.effective_session_expiry_interval, Some(0));
        assert!(store.current().is_some());

        eventloop.checkpoint_after_connection_loss().await.unwrap();

        assert!(store.current().is_none());
    }

    #[tokio::test]
    async fn disconnect_without_expiry_property_saves_store_when_connect_option_is_nonzero() {
        // MQTT-3.1.2-23: when the effective Session Expiry Interval is greater than
        // 0, the client MUST store the Session State after the Network Connection
        // closes. A DISCONNECT that omits the Session Expiry Interval property must
        // fall back to the CONNECT option (here 60),
        // so the persisted session is saved rather than cleared.
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        let disconnect = Disconnect::new(DisconnectReasonCode::NormalDisconnection);
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::DisconnectNow(disconnect)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Stop);
        assert!(should_flush);
        assert_eq!(checkpoint_action, SessionCheckpointAction::Save);

        eventloop
            .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await
            .unwrap();

        let saved = store
            .current()
            .expect("session state must be retained when effective expiry is greater than 0");
        assert_eq!(saved.client_id, "test-client");
        assert_eq!(saved.session_expiry_interval, Some(60));
    }

    #[tokio::test]
    async fn disconnect_with_uint_max_expiry_saves_store() {
        // MQTT-3.1.2-23 read with 3.1.2.11.2: a Session Expiry Interval of
        // 0xFFFFFFFF means the Session never expires, so it must be treated as
        // greater than 0 and stored. This guards the UINT_MAX sentinel boundary
        // in the disconnect expiry decision.
        let store = CapturingSessionStore::new();
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(u32::MAX))
            .set_session_store(store.clone());
        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));

        eventloop.persisted_session_save().save().await.unwrap();
        assert!(store.current().is_some());

        let disconnect = Disconnect::new_with_properties(
            DisconnectReasonCode::NormalDisconnection,
            crate::mqttbytes::v5::DisconnectProperties {
                session_expiry_interval: Some(u32::MAX),
                reason_string: None,
                user_properties: Vec::new(),
                server_reference: None,
            },
        );
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                RequestEnvelope::plain(Request::DisconnectNow(disconnect)),
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Stop);
        assert!(should_flush);
        assert_eq!(
            checkpoint_action,
            SessionCheckpointAction::ApplySessionExpiry(Some(u32::MAX))
        );

        eventloop
            .flush_request_batch(should_flush, qos0_notices, checkpoint_action)
            .await
            .unwrap();

        let saved = store
            .current()
            .expect("session state must be retained when Session Expiry Interval is UINT_MAX");
        assert_eq!(saved.client_id, "test-client");
        assert_eq!(saved.session_expiry_interval, Some(u32::MAX));
    }

    #[tokio::test]
    async fn reconnect_replay_preserves_pending_subscribe_packet_identifier() {
        let mut eventloop = build_eventloop(false);
        eventloop
            .state
            .handle_outgoing_packet(Request::Subscribe(subscribe()))
            .unwrap();

        eventloop.clean();
        let envelope = eventloop
            .pending
            .pop_front()
            .expect("pending subscribe should be replayed after reconnect");
        assert!(envelope.replay);
        let (client, _peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        let mut should_flush = false;
        let mut qos0_notices = Vec::new();
        let mut checkpoint_action = SessionCheckpointAction::Save;

        let keep_batching = eventloop
            .handle_request_internal(
                envelope,
                &mut should_flush,
                &mut qos0_notices,
                &mut checkpoint_action,
            )
            .await
            .unwrap();

        assert_eq!(keep_batching, BatchControl::Continue);
        assert!(should_flush);
        assert!(qos0_notices.is_empty());
        assert!(eventloop.state.pending_subscribe.contains_key(&1));
        assert_eq!(
            eventloop.state.events.pop_front(),
            Some(Event::Outgoing(Outgoing::Subscribe(1)))
        );
    }

    #[test]
    fn connack_reconcile_keeps_incomplete_incoming_qos2_when_resumed_session_exists() {
        let mut eventloop = build_eventloop_with_pending(false);
        mark_local_session(&mut eventloop);
        let mut publish = publish(QoS::ExactlyOnce);
        publish.pkid = 7;
        eventloop
            .state
            .handle_incoming_packet(Incoming::Publish(publish))
            .unwrap();
        eventloop.clean();

        eventloop.reconcile_connack_session(true).unwrap();

        let packet = eventloop
            .state
            .handle_incoming_packet(Incoming::PubRel(PubRel::new(7, None)))
            .unwrap()
            .unwrap();
        assert!(matches!(packet, Packet::PubComp(pubcomp) if pubcomp.pkid == 7));
    }

    #[test]
    fn connack_reconcile_clears_incomplete_incoming_qos2_when_resumed_session_is_missing() {
        let mut eventloop = build_eventloop_with_pending(false);
        mark_local_session(&mut eventloop);
        let mut publish = publish(QoS::ExactlyOnce);
        publish.pkid = 7;
        eventloop
            .state
            .handle_incoming_packet(Incoming::Publish(publish))
            .unwrap();
        eventloop.clean();

        eventloop.reconcile_connack_session(false).unwrap();

        let packet = eventloop
            .state
            .handle_incoming_packet(Incoming::PubRel(PubRel::new(7, None)))
            .unwrap()
            .unwrap();
        assert!(
            matches!(packet, Packet::PubComp(pubcomp) if pubcomp.pkid == 7
                && pubcomp.reason == PubCompReason::PacketIdentifierNotFound)
        );
    }

    #[test]
    fn reset_session_state_clears_local_session_marker() {
        let mut eventloop = build_eventloop(false);
        mark_local_session(&mut eventloop);

        eventloop.reset_session_state();

        assert!(eventloop.session.installed().is_none());
    }

    #[test]
    fn reconnect_keeps_state_when_session_identity_is_unchanged() {
        let mut eventloop = build_eventloop_with_pending(false);
        mark_local_session(&mut eventloop);

        eventloop.prepare_session_for_connect();

        assert_eq!(eventloop.pending_len(), 1);
        assert_eq!(
            eventloop
                .session
                .installed()
                .map(|identity| identity.key.client_id()),
            Some("test-client")
        );
    }

    #[test]
    fn reconnect_resets_state_when_store_scope_changes() {
        let mut eventloop = build_eventloop_with_pending(false);
        eventloop.options.set_session_store_scope("scope-a");
        mark_local_session(&mut eventloop);
        eventloop.options.set_session_store_scope("scope-b");

        eventloop.prepare_session_for_connect();

        assert!(eventloop.pending_is_empty());
        assert!(eventloop.session.installed().is_none());
        assert!(eventloop.session.identity().matches(&eventloop.options));
        assert!(!eventloop.session_store.loaded);
    }

    #[test]
    fn reconnect_resets_state_when_client_id_changes() {
        let mut eventloop = build_eventloop_with_pending(false);
        mark_local_session(&mut eventloop);
        eventloop.options.set_client_id("other-client".to_owned());

        eventloop.prepare_session_for_connect();

        assert!(eventloop.pending_is_empty());
        assert!(eventloop.session.installed().is_none());
        assert!(eventloop.session.identity().matches(&eventloop.options));
    }

    // MQTT-3.1.0-1: After a Network Connection is established by a Client to a Server,
    // the first packet sent from the Client to the Server MUST be a CONNECT packet.
    #[tokio::test]
    async fn mqtt_connect_sends_connect_as_first_packet_on_the_wire() {
        let mut options = MqttOptions::new("test-client", "localhost");
        let connack = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        };

        let (client, mut peer) = tokio::io::duplex(1024);
        let mut network = Network::new(client, Some(1024));
        let mut state = MqttState::new_internal(
            10,
            AckMode::Automatic,
            options.topic_alias_policy(),
            options.topic_alias_max().unwrap_or(0),
            options.receive_maximum().unwrap_or(u16::MAX),
            options.authentication_method(),
            options.auth_manager(),
        );

        let broker = async {
            let connect_bytes = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            connect_bytes
        };

        let (result, connect_bytes) =
            tokio::join!(mqtt_connect(&mut options, &mut network, &mut state), broker);
        result.unwrap();

        // Parse the first packet from the raw bytes written by the client.
        let mut stream = BytesMut::from(&connect_bytes[..]);
        let packet = Packet::read(&mut stream, Some(1024)).unwrap();

        assert!(
            matches!(packet, Packet::Connect(..)),
            "first packet on the wire must be CONNECT, got {packet:?}"
        );
    }

    #[tokio::test]
    async fn poll_does_not_commit_network_after_failed_post_connack_transition() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options
            .set_clean_start(false)
            .set_socket_connector(move |_host, _network_options| {
                let peer_tx = peer_tx.clone();
                async move {
                    let (client, peer) = tokio::io::duplex(1024);
                    peer_tx.send(peer).unwrap();
                    Ok(client)
                }
            });

        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        mark_local_session(&mut eventloop);
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_receive_max(10)))
            .unwrap();
        eventloop.state.events.clear();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            ConnAck {
                session_present: true,
                code: ConnectReturnCode::Success,
                properties: None,
            }
            .write(&mut encoded_connack)
            .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();

            let mut byte = [0];
            peer.read(&mut byte).await.unwrap()
        });

        let error = eventloop.poll().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::MqttState(StateError::ProtocolViolation(
                crate::ProtocolViolation::DuplicateConnAck
            ))
        ));
        assert!(eventloop.network.is_none());
        assert!(eventloop.keepalive_timeout.is_none());
        assert!(eventloop.state.events.is_empty());

        assert_eq!(broker.await.unwrap(), 0);
    }

    // MQTT-3.1.0-1: Verify that poll() cannot process user requests before
    // establishing the network connection (which sends CONNECT).
    #[tokio::test]
    async fn poll_sends_connect_before_queued_requests() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        request_tx
            .send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let first_packet = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }
            .write(&mut encoded_connack)
            .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            let second_packet = read_packet_bytes(&mut peer).await;
            (first_packet, second_packet)
        });

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::ConnAck(_))
        ));
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        ));

        let (first_packet, second_packet) = broker.await.unwrap();
        let mut first_stream = BytesMut::from(&first_packet[..]);
        let mut second_stream = BytesMut::from(&second_packet[..]);
        assert!(matches!(
            Packet::read(&mut first_stream, Some(1024)).unwrap(),
            Packet::Connect(..)
        ));
        assert!(matches!(
            Packet::read(&mut second_stream, Some(1024)).unwrap(),
            Packet::PingReq
        ));
    }

    #[tokio::test]
    async fn queued_requests_are_withheld_until_successful_connack() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        request_tx
            .send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let first_packet = read_packet_bytes(&mut peer).await;
            let no_second_before_connack =
                time::timeout(Duration::from_millis(50), read_packet_bytes(&mut peer))
                    .await
                    .is_err();

            let mut encoded_connack = BytesMut::new();
            ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }
            .write(&mut encoded_connack)
            .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();

            let second_packet = read_packet_bytes(&mut peer).await;
            (first_packet, no_second_before_connack, second_packet)
        });

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::ConnAck(_))
        ));
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        ));

        let (first_packet, no_second_before_connack, second_packet) = broker.await.unwrap();
        let mut first_stream = BytesMut::from(&first_packet[..]);
        let mut second_stream = BytesMut::from(&second_packet[..]);

        assert!(matches!(
            Packet::read(&mut first_stream, Some(1024)).unwrap(),
            Packet::Connect(..)
        ));
        assert!(
            no_second_before_connack,
            "queued request was observable on the wire before CONNACK"
        );
        assert!(matches!(
            Packet::read(&mut second_stream, Some(1024)).unwrap(),
            Packet::PingReq
        ));
    }

    // [MQTT-3.1.2-30]: When the CONNECT carries an Authentication Method, the
    // client MUST NOT send any packet other than AUTH or DISCONNECT before it
    // receives a CONNACK. This combines the enhanced-auth CONNECT path (which
    // the *_authentication_method tests exercise without a queued user request)
    // with a queued user request (which queued_requests_are_withheld_* exercises
    // without an Authentication Method). The wire must show CONNECT, then only
    // AUTH packets during the challenge exchange, and the Subscribe must appear
    // only after CONNACK.
    //
    // The exchange is driven across multiple AUTH Continue rounds (SCRAM-style
    // multi-step auth) so the withholding guarantee holds for the whole exchange,
    // not only the first round. This guards against a future fast-path that might
    // flush pending user requests partway through the CONNECT read loop.
    #[tokio::test]
    async fn enhanced_auth_withholds_queued_user_request_until_connack() {
        const AUTH_METHOD: &str = "SCRAM-SHA-256";
        // Number of AUTH Continue challenge/response rounds before CONNACK. More
        // than one proves the withholding guarantee holds across a multi-step
        // exchange, not just the first round.
        const AUTH_ROUNDS: usize = 3;

        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_authentication_method(Some(AUTH_METHOD.to_owned()));
        // On each AUTH Continue from the broker, reply with AUTH Continue so the
        // client actually emits an AUTH packet on the wire during CONNECT.
        options.set_auth_manager(Arc::new(Mutex::new(StaticAuthManager {
            response: Ok(Some(AuthProperties {
                method: Some(AUTH_METHOD.to_owned()),
                ..Default::default()
            })),
        })));
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);
        // Queue a user request before the connection is established.
        request_tx
            .send(RequestEnvelope::plain(Request::Subscribe(Subscribe::new(
                SubscribeFilter::new("hello/topic", QoS::AtMostOnce),
                None,
            ))))
            .unwrap();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();

            // First packet must be CONNECT.
            let connect_bytes = read_packet_bytes(&mut peer).await;

            // Drive several AUTH Continue challenge/response rounds before
            // CONNACK (SCRAM-style multi-step exchange). Each round the only
            // packet the client may emit is its AUTH Continue reply.
            let mut auth_reply_bytes = Vec::with_capacity(AUTH_ROUNDS);
            for _ in 0..AUTH_ROUNDS {
                let mut challenge = BytesMut::new();
                Packet::Auth(Auth::new(
                    AuthReasonCode::Continue,
                    Some(AuthProperties {
                        method: Some(AUTH_METHOD.to_owned()),
                        ..Default::default()
                    }),
                ))
                .write(&mut challenge, None)
                .unwrap();
                peer.write_all(&challenge).await.unwrap();

                // The only packet the client may emit now is its AUTH reply.
                auth_reply_bytes.push(read_packet_bytes(&mut peer).await);
            }

            // While still pre-CONNACK, no other packet (notably not the queued
            // Subscribe) may be observable on the wire.
            let no_extra_packet_before_connack =
                time::timeout(Duration::from_millis(50), read_packet_bytes(&mut peer))
                    .await
                    .is_err();

            let mut encoded_connack = BytesMut::new();
            build_connack_with_authentication_method(Some(AUTH_METHOD))
                .write(&mut encoded_connack)
                .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();

            // After CONNACK the withheld Subscribe is finally sent.
            let post_connack_bytes = read_packet_bytes(&mut peer).await;

            (
                connect_bytes,
                auth_reply_bytes,
                no_extra_packet_before_connack,
                post_connack_bytes,
            )
        });

        // Drain the auth-lifecycle events and AUTH packets that the CONNECT phase
        // emits before the ConnAck. Per [MQTT-3.1.2-30], the only packets the
        // client may send before CONNACK are AUTH or DISCONNECT. The only
        // permissible pre-CONNACK events are therefore auth lifecycle events and
        // AUTH-related packets; no outgoing user activity may surface.
        //
        // Each AUTH round surfaces several auth-lifecycle/AUTH events, so the
        // bound scales with the number of rounds.
        let mut saw_connack = false;
        for _ in 0..(4 + AUTH_ROUNDS * 4) {
            match eventloop.poll().await.unwrap() {
                Event::Auth(_) => continue,
                Event::Incoming(Packet::Auth(_)) => continue,
                Event::Outgoing(Outgoing::Auth) => continue,
                Event::Incoming(Packet::ConnAck(_)) => {
                    saw_connack = true;
                    break;
                }
                other => {
                    panic!(
                        "unexpected event surfaced before CONNACK: {other:?} — \
                         [MQTT-3.1.2-30] requires that no non-AUTH/DISCONNECT \
                         packets be sent before CONNACK when Authentication Method is set"
                    )
                }
            }
        }
        assert!(saw_connack, "CONNACK was never surfaced by poll()");

        // After CONNACK the auth-success lifecycle event and the withheld Subscribe
        // are surfaced. Drain auth events first, then assert the Subscribe.
        loop {
            match eventloop.poll().await.unwrap() {
                Event::Auth(_) => continue,
                Event::Outgoing(Outgoing::Subscribe(_)) => break,
                other => panic!("unexpected post-CONNACK event: {other:?}"),
            }
        }

        let (connect_bytes, auth_reply_bytes, no_extra_packet_before_connack, post_connack_bytes) =
            broker.await.unwrap();

        let mut stream = BytesMut::from(&connect_bytes[..]);
        assert!(
            matches!(
                Packet::read(&mut stream, Some(1024)).unwrap(),
                Packet::Connect(..)
            ),
            "first packet on the wire must be CONNECT"
        );

        // Every reply across all AUTH rounds must be an AUTH Continue — never
        // the queued Subscribe or any other packet type.
        assert_eq!(
            auth_reply_bytes.len(),
            AUTH_ROUNDS,
            "expected one AUTH reply per challenge round"
        );
        for (i, reply) in auth_reply_bytes.iter().enumerate() {
            let mut stream = BytesMut::from(&reply[..]);
            assert!(
                matches!(
                    Packet::read(&mut stream, Some(1024)).unwrap(),
                    Packet::Auth(auth) if auth.code == AuthReasonCode::Continue
                ),
                "round {i}: only AUTH may be sent during the CONNECT auth exchange"
            );
        }

        assert!(
            no_extra_packet_before_connack,
            "queued Subscribe was observable on the wire before CONNACK"
        );

        let mut stream = BytesMut::from(&post_connack_bytes[..]);
        assert!(
            matches!(
                Packet::read(&mut stream, Some(1024)).unwrap(),
                Packet::Subscribe(..)
            ),
            "withheld Subscribe must be sent only after CONNACK"
        );
    }

    #[tokio::test]
    async fn enhanced_auth_events_are_drained_before_a_connack_redirect() {
        const AUTH_METHOD: &str = "SCRAM-SHA-256";

        let (peer_tx, peer_rx) = flume::bounded(1);
        let attempted_endpoints = Arc::new(Mutex::new(Vec::new()));
        let captured_endpoints = attempted_endpoints.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("test-client", "primary.example");
        options
            .set_authentication_method(Some(AUTH_METHOD.to_owned()))
            .set_auth_manager(Arc::new(Mutex::new(StaticAuthManager {
                response: Ok(Some(AuthProperties {
                    method: Some(AUTH_METHOD.to_owned()),
                    ..Default::default()
                })),
            })))
            .set_redirect_policy(policy)
            .set_socket_connector(move |endpoint, _network_options| {
                let peer_tx = peer_tx.clone();
                let captured_endpoints = captured_endpoints.clone();
                async move {
                    captured_endpoints.lock().unwrap().push(endpoint.clone());
                    if endpoint == "primary.example:1883" {
                        let (client, peer) = tokio::io::duplex(1024);
                        peer_tx.send(peer).unwrap();
                        Ok(client)
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            "redirect target not available",
                        ))
                    }
                }
            });
        let mut eventloop = EventLoop::new(options, 1);

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;

            let mut challenge = BytesMut::new();
            Packet::Auth(Auth::new(
                AuthReasonCode::Continue,
                Some(AuthProperties {
                    method: Some(AUTH_METHOD.to_owned()),
                    ..Default::default()
                }),
            ))
            .write(&mut challenge, None)
            .unwrap();
            peer.write_all(&challenge).await.unwrap();
            let _auth_reply = read_packet_bytes(&mut peer).await;

            let mut connack = build_connack_with_authentication_method(Some(AUTH_METHOD));
            connack.code = ConnectReturnCode::UseAnotherServer;
            connack.properties.as_mut().unwrap().server_reference =
                Some("backup.example".to_owned());
            let mut encoded = BytesMut::new();
            connack.write(&mut encoded).unwrap();
            peer.write_all(&encoded).await.unwrap();
        });

        let mut saw_incoming_auth = false;
        let mut saw_redirect_failure = false;
        let mut saw_redirect = false;
        for _ in 0..12 {
            let event = eventloop.poll().await.unwrap();
            assert_eq!(
                attempted_endpoints.lock().unwrap().as_slice(),
                ["primary.example:1883"],
                "redirect target was attempted before original handshake events drained"
            );
            match event {
                Event::Incoming(Incoming::Auth(_)) => saw_incoming_auth = true,
                Event::Auth(crate::AuthEvent::Failed {
                    reason: crate::AuthFailureReason::Redirected,
                    ..
                }) => saw_redirect_failure = true,
                Event::Auth(_) | Event::Outgoing(Outgoing::Auth) => {}
                Event::Redirect(_) => {
                    saw_redirect = true;
                    break;
                }
                other => panic!("unexpected pre-redirect handshake event: {other:?}"),
            }
        }
        broker.await.unwrap();
        assert!(saw_incoming_auth);
        assert!(saw_redirect_failure);
        assert!(saw_redirect);

        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::FollowFailed(_),
                ..
            }))
        ));
        assert_eq!(
            attempted_endpoints.lock().unwrap().as_slice(),
            ["primary.example:1883", "backup.example:1883"]
        );
    }

    #[tokio::test]
    async fn duplicate_connack_after_connection_establishment_sends_protocol_error_disconnect() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;

            let mut encoded_connack = BytesMut::new();
            ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }
            .write(&mut encoded_connack)
            .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            peer.write_all(&encoded_connack).await.unwrap();

            read_packet_bytes(&mut peer).await
        });

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::ConnAck(_))
        ));

        let err = eventloop.poll().await.unwrap_err();
        assert!(matches!(
            err,
            ConnectionError::MqttState(StateError::ProtocolViolation(
                crate::ProtocolViolation::DuplicateConnAck
            ))
        ));

        let disconnect_bytes = broker.await.unwrap();
        let mut stream = BytesMut::from(&disconnect_bytes[..]);
        assert!(matches!(
            Packet::read(&mut stream, Some(1024)).unwrap(),
            Packet::Disconnect(Disconnect {
                reason_code: DisconnectReasonCode::ProtocolError,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn poll_records_assigned_client_identifier_as_session_client_id() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("", "localhost");
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);
        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut connack = build_connack_with_receive_max(10);
            connack
                .properties
                .as_mut()
                .unwrap()
                .assigned_client_identifier = Some("server-assigned-client".to_owned());

            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        });

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::ConnAck(_))
        ));
        broker.await.unwrap();

        assert_eq!(eventloop.options.client_id(), "server-assigned-client");
        assert_eq!(
            eventloop
                .session
                .installed()
                .map(|identity| identity.key.client_id()),
            Some("server-assigned-client")
        );
    }

    // MQTT-3.1.3-2: The ClientID MUST be used by Clients and by Servers to identify
    // state that they hold relating to this MQTT Session. An unacked outgoing QoS 1
    // publish must survive a network failure and reconnection with the same ClientID.
    #[tokio::test]
    async fn poll_preserves_pending_state_across_reconnect_with_same_client_id() {
        let (peer_tx, peer_rx) = flume::bounded(2);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_clean_start(false);
        options.set_keep_alive(0);
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, _request_tx) = EventLoop::new_for_async_client(options, 1);

        // Seed an unacked QoS 1 publish in outgoing_pub, simulating a previous session.
        eventloop
            .state
            .seed_outgoing_publish(1, publish(QoS::AtLeastOnce));
        eventloop.state.inflight = 1;
        mark_local_session(&mut eventloop);

        let broker = tokio::spawn(async move {
            // First connection: CONNACK with session_present=true (session resumed).
            // Broker drops the peer after sending CONNACK to simulate network failure.
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let connack = ConnAck {
                session_present: true,
                code: ConnectReturnCode::Success,
                properties: None,
            };
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            drop(peer);

            // Second connection: CONNACK with session_present=true (session resumed).
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            connack.write(&mut encoded_connack).unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
        });

        // First poll: connects, session_present=true preserves outgoing_pub.
        let event = eventloop.poll().await.unwrap();
        assert!(matches!(
            event,
            Event::Incoming(Packet::ConnAck(ref connack)) if connack.session_present
        ));
        assert_eq!(
            eventloop
                .session
                .installed()
                .map(|identity| identity.key.client_id()),
            Some("test-client")
        );

        // Second poll: network read fails (peer dropped), clean() moves
        // outgoing_pub to pending.
        let err = eventloop.poll().await.unwrap_err();
        assert!(!matches!(err, ConnectionError::RequestsDone));

        // Pending state must exist after clean().
        assert_eq!(eventloop.pending_len(), 1);
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::Publish(_))
        ));

        // Third poll: reconnects with same ClientID, session resumed.
        let event = eventloop.poll().await.unwrap();
        assert!(matches!(
            event,
            Event::Incoming(Packet::ConnAck(ref connack)) if connack.session_present
        ));

        // The unacked publish from the previous session must survive.
        assert_eq!(eventloop.pending_len(), 1);
        assert!(matches!(
            pending_front_request(&eventloop),
            Some(Request::Publish(p)) if p.pkid == 1
        ));

        broker.await.unwrap();
    }

    // MQTT-3.1.0-2: A Client can only send the CONNECT packet once over a Network Connection.
    // The Request enum has no Connect variant, so users cannot submit a CONNECT
    // through the request channel. This is a compile-time invariant.
    #[test]
    fn request_enum_has_no_connect_variant() {
        use crate::mqttbytes::v5::{
            Auth, SubAck, SubscribeFilter, SubscribeReasonCode, UnsubAck, UnsubAckReason,
        };
        use std::mem::discriminant;

        // Explicitly enumerate the current variants to make the request-channel
        // surface visible in the MQTT-3.1.0-2 regression tests.
        let variants: Vec<_> = [
            discriminant(&Request::Publish(Publish::new(
                "t",
                QoS::AtMostOnce,
                vec![],
                None,
            ))),
            discriminant(&Request::PubAck(PubAck::new(1, None))),
            discriminant(&Request::PubRec(PubRec::new(1, None))),
            discriminant(&Request::PubComp(PubComp::new(1, None))),
            discriminant(&Request::PubRel(PubRel::new(1, None))),
            discriminant(&Request::PingReq),
            discriminant(&Request::PingResp),
            discriminant(&Request::Subscribe(Subscribe::new(
                SubscribeFilter::new("t", QoS::AtMostOnce),
                None,
            ))),
            discriminant(&Request::SubAck(SubAck {
                pkid: 1,
                return_codes: vec![SubscribeReasonCode::Success(QoS::AtMostOnce)],
                properties: None,
            })),
            discriminant(&Request::Unsubscribe(Unsubscribe::new("t", None))),
            discriminant(&Request::UnsubAck(UnsubAck {
                pkid: 1,
                reasons: vec![UnsubAckReason::Success],
                properties: None,
            })),
            discriminant(&Request::Auth(Auth::new(AuthReasonCode::Success, None))),
            discriminant(&Request::Disconnect(Disconnect::new(
                DisconnectReasonCode::NormalDisconnection,
            ))),
            discriminant(&Request::DisconnectNow(Disconnect::new(
                DisconnectReasonCode::NormalDisconnection,
            ))),
            discriminant(&Request::DisconnectWithTimeout(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
                Duration::from_secs(1),
            )),
        ]
        .into_iter()
        .collect();

        // There are exactly 15 documented Request variants.
        assert_eq!(
            variants.len(),
            15,
            "Request should have exactly 15 documented variants"
        );
    }

    // MQTT-3.1.0-2: Verify that after mqtt_connect succeeds, the eventloop
    // never sends another CONNECT on the same network connection. The select()
    // loop only processes Request variants, none of which is Connect.
    #[tokio::test]
    async fn eventloop_sends_only_one_connect_per_network_connection() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let mut options = MqttOptions::new("test-client", "localhost");
        options.set_socket_connector(move |_host, _network_options| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send(peer).unwrap();
                Ok(client)
            }
        });

        let (mut eventloop, request_tx) = EventLoop::new_for_async_client(options, 1);

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let first_packet = read_packet_bytes(&mut peer).await;
            let mut encoded_connack = BytesMut::new();
            ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }
            .write(&mut encoded_connack)
            .unwrap();
            peer.write_all(&encoded_connack).await.unwrap();
            let second_packet = read_packet_bytes(&mut peer).await;
            (first_packet, second_packet)
        });

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::ConnAck(_))
        ));
        request_tx
            .send(RequestEnvelope::plain(Request::PingReq))
            .unwrap();
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PingReq)
        ));

        let (first_packet, second_packet) = broker.await.unwrap();
        let mut first_stream = BytesMut::from(&first_packet[..]);
        let mut second_stream = BytesMut::from(&second_packet[..]);
        assert!(matches!(
            Packet::read(&mut first_stream, Some(1024)).unwrap(),
            Packet::Connect(..)
        ));
        assert!(matches!(
            Packet::read(&mut second_stream, Some(1024)).unwrap(),
            Packet::PingReq
        ));
    }

    fn redirect_outcome(
        reason: RedirectReason,
        source: RedirectSource,
        reference: Option<&str>,
    ) -> RedirectOutcome {
        RedirectOutcome {
            reason,
            source,
            server_reference: reference.map(str::to_owned),
        }
    }

    #[cfg(feature = "use-rustls-no-provider")]
    fn redirect_test_tls_transport() -> Transport {
        Transport::tls(Vec::new(), None, None)
    }

    #[cfg(all(feature = "custom-tls", not(feature = "use-rustls-no-provider")))]
    fn redirect_test_tls_transport() -> Transport {
        Transport::tls_with_config(crate::tls::test_tls_config())
    }

    #[test]
    fn redirect_is_structured_when_policy_is_disabled() {
        let mut eventloop = EventLoop::new(MqttOptions::new("client", "localhost"), 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("backup.example:8883"),
        );

        let error = eventloop
            .handle_redirect_outcome(outcome.clone())
            .unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::Disabled,
            }) if actual == outcome
        ));
    }

    #[tokio::test]
    async fn batched_events_are_delivered_before_a_redirect_transition() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_read_batch_size(10).set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .state
            .handle_incoming_packet(Incoming::ConnAck(build_connack_with_receive_max(10)))
            .unwrap();
        eventloop.state.events.clear();

        let (client, mut broker) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(client, Some(1024)));
        let publish = Publish::new(
            "redirect/batch",
            QoS::AtMostOnce,
            b"before redirect".to_vec(),
            None,
        );
        let disconnect = Disconnect::new_with_properties(
            DisconnectReasonCode::UseAnotherServer,
            crate::DisconnectProperties {
                session_expiry_interval: None,
                reason_string: None,
                user_properties: vec![],
                server_reference: Some("backup.example".to_owned()),
            },
        );
        let mut packets = BytesMut::new();
        publish.write(&mut packets).unwrap();
        disconnect.write(&mut packets).unwrap();
        broker.write_all(&packets).await.unwrap();

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Incoming::Publish(actual))
                if actual.topic == "redirect/batch"
                    && actual.payload == Bytes::from_static(b"before redirect")
        ));
        assert!(eventloop.pending_server_redirect.is_some());
        assert!(eventloop.network.is_some());

        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Redirect(RedirectOutcome {
                reason: RedirectReason::UseAnotherServer,
                source: RedirectSource::Disconnect,
                ..
            })
        ));
        assert!(eventloop.pending_server_redirect.is_none());
        assert!(eventloop.network.is_none());
    }

    #[tokio::test]
    async fn isolated_connack_redirect_fails_requests_still_waiting_in_channels() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let (mut eventloop, request_tx, control_tx, _immediate_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(2),
            );
        let (publish_tx, publish_notice) = PublishNoticeTx::new();
        request_tx
            .try_send(RequestEnvelope::tracked_publish(
                Publish::new("queued", QoS::AtLeastOnce, vec![1], None),
                publish_tx,
            ))
            .unwrap();
        let (auth_tx, auth_notice) = AuthNoticeTx::new();
        control_tx
            .try_send(RequestEnvelope::tracked_auth(
                Auth::new(AuthReasonCode::ReAuthenticate, None),
                auth_tx,
            ))
            .unwrap();

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("backup.example"),
            ))
            .unwrap();

        assert!(eventloop.requests_rx.is_empty());
        assert!(eventloop.control_requests_rx.is_empty());
        assert_eq!(
            publish_notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Redirected
        );
        assert_eq!(
            auth_notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::Redirected
        );
    }

    fn subscription_redirect_options(throttle: Duration) -> MqttOptions {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap()
                    .client_id(RedirectClientId::Reuse)
                    .session(RedirectSession::Reuse {
                        store_scope: "shared".into(),
                    }),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store_scope("shared")
            .set_pending_throttle(throttle)
            .set_redirect_policy(policy);
        options
    }

    async fn connect_to_resumed_redirect(eventloop: &mut EventLoop) -> DuplexStream {
        let (peer_tx, peer_rx) = flume::bounded(1);
        eventloop.options.set_socket_connector(move |_, _| {
            let peer_tx = peer_tx.clone();
            async move {
                let (socket, peer) = tokio::io::duplex(1024);
                peer_tx.try_send(peer).unwrap();
                Ok(socket)
            }
        });
        let (event, peer) = tokio::join!(eventloop.poll(), async {
            let mut peer = peer_rx.recv_async().await.unwrap();
            assert_eq!(read_packet_bytes(&mut peer).await[0], 0x10);
            peer.write_all(&[0x20, 0x03, 0x01, 0x00, 0x00])
                .await
                .unwrap();
            peer
        });
        assert!(
            matches!(event.unwrap(), Event::Incoming(Incoming::ConnAck(connack)) if connack.session_present)
        );
        peer
    }

    #[tokio::test(start_paused = true)]
    async fn session_preserving_redirect_keeps_fresh_controls_behind_pending_replay() {
        let throttle = Duration::from_millis(100);
        let options = subscription_redirect_options(throttle);
        let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
        mark_local_session(&mut eventloop);
        eventloop
            .state
            .handle_outgoing_packet(Request::Subscribe(subscribe()))
            .unwrap();
        eventloop.clean();

        let _notice = client.try_unsubscribe_tracked("hello/world").unwrap();
        client
            .try_manual_ack(crate::ManualAck::PubAck(PubAck::new(7, None)))
            .unwrap();
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );
        assert!(matches!(
            eventloop
                .complete_server_redirect(outcome, true)
                .await
                .unwrap(),
            Event::Redirect(_)
        ));
        assert!(
            eventloop
                .active_redirect
                .as_ref()
                .unwrap()
                .session_preserved
        );

        let mut broker = connect_to_resumed_redirect(&mut eventloop).await;

        let started = time::Instant::now();
        assert!(matches!(
            time::timeout(throttle * 2, eventloop.select())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::Subscribe(_))
        ));
        assert_eq!(read_packet_bytes(&mut broker).await[0], 0x82);
        assert!(started.elapsed() >= throttle);

        assert!(matches!(
            time::timeout(throttle / 2, eventloop.select())
                .await
                .expect("the fresh UNSUBSCRIBE should skip the replay delay")
                .unwrap(),
            Event::Outgoing(Outgoing::Unsubscribe(_))
        ));
        assert_eq!(read_packet_bytes(&mut broker).await[0], 0xa2);
        assert!(eventloop.pending_is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn redirect_collected_subscribe_progresses_during_network_traffic() {
        let throttle = Duration::from_millis(100);
        let options = subscription_redirect_options(throttle);
        let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
        mark_local_session(&mut eventloop);
        let _notice = client
            .try_subscribe_tracked("hello/world", QoS::AtMostOnce)
            .unwrap();
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );
        assert!(matches!(
            eventloop
                .complete_server_redirect(outcome, true)
                .await
                .unwrap(),
            Event::Redirect(_)
        ));
        let mut broker = connect_to_resumed_redirect(&mut eventloop).await;
        broker.write_all(&[0xd0, 0x00]).await.unwrap();
        eventloop.next_poll_source = PollSource::Network;
        let traffic = tokio::spawn(async move {
            loop {
                time::sleep(Duration::from_millis(10)).await;
                broker.write_all(&[0xd0, 0x00]).await.unwrap();
            }
        });

        let outgoing = time::timeout(throttle, async {
            loop {
                match eventloop.select().await.unwrap() {
                    Event::Incoming(Incoming::PingResp) => {}
                    Event::Outgoing(Outgoing::Subscribe(_)) => break,
                    event => panic!("unexpected event: {event:?}"),
                }
            }
        })
        .await;
        traffic.abort();
        outgoing.expect("the redirect-collected SUBSCRIBE should skip the replay delay");
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_throttles_buffered_subscriptions() {
        let throttle = Duration::from_millis(100);
        let mut options = MqttOptions::new("client", "localhost");
        options.set_pending_throttle(throttle);
        let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
        let _notice = client
            .try_subscribe_tracked("hello/world", QoS::AtMostOnce)
            .unwrap();
        eventloop.clean();

        let started = time::Instant::now();
        let subscribe = EventLoop::next_pending_request(
            &mut eventloop.pending,
            &mut eventloop.pending_wait_started,
            throttle,
        )
        .await
        .unwrap();
        assert!(!subscribe.replay && matches!(subscribe.request, Request::Subscribe(_)));
        assert!(started.elapsed() >= throttle);
    }

    #[tokio::test(start_paused = true)]
    async fn redirect_callback_controls_make_progress_with_throttled_replay() {
        let traffic_interval = Duration::from_millis(10);
        let throttle = Duration::from_millis(100);
        for auth_only in [true, false] {
            let mut options = MqttOptions::new("client", "primary.example");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store_scope("shared")
                .set_authentication_method(Some("test".into()))
                .set_pending_throttle(throttle);
            let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
            let callback_client = client.clone();
            eventloop
                .options
                .set_redirect_policy(crate::RedirectPolicy::new(
                    std::num::NonZeroUsize::new(1).unwrap(),
                    move |context| {
                        if auth_only {
                            callback_client.try_reauth_tracked(None).unwrap();
                        } else {
                            callback_client
                                .try_unsubscribe_tracked("hello/world")
                                .unwrap();
                        }
                        RedirectDecision::follow(
                            RedirectTargetProfile::isolated(
                                context.references[0].clone(),
                                Transport::tcp(),
                            )
                            .unwrap()
                            .client_id(RedirectClientId::Reuse)
                            .session(RedirectSession::Reuse {
                                store_scope: "shared".into(),
                            })
                            .reuse_authentication(Default::default()),
                        )
                    },
                ));
            mark_local_session(&mut eventloop);
            if !auth_only {
                eventloop
                    .state
                    .handle_outgoing_packet(Request::Subscribe(subscribe()))
                    .unwrap();
                eventloop.clean();
            }
            let outcome = redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("backup.example"),
            );
            assert!(matches!(
                eventloop
                    .complete_server_redirect(outcome, true)
                    .await
                    .unwrap(),
                Event::Redirect(_)
            ));
            assert!(
                eventloop
                    .active_redirect
                    .as_ref()
                    .unwrap()
                    .session_preserved
            );
            let (network, mut broker) = tokio::io::duplex(1024);
            eventloop.network = Some(Network::new(network, Some(1024)));
            let traffic = tokio::spawn(async move {
                let mut interval = time::interval(traffic_interval);
                loop {
                    interval.tick().await;
                    broker.write_all(&[0xd0, 0]).await.unwrap();
                }
            });
            let started = Instant::now();
            let mut reads = 0;
            let admitted = time::timeout(Duration::from_millis(350), async {
                let mut admitted = Vec::new();
                while admitted.len() < if auth_only { 1 } else { 2 } {
                    match eventloop.next_ready().await {
                        PollReady::Network(Some(Ok(_))) => reads += 1,
                        PollReady::Request(Ok(envelope)) => admitted.push(envelope),
                        _ => panic!("unexpected poll outcome"),
                    }
                }
                admitted
            })
            .await;
            traffic.abort();
            let admitted = admitted.expect("network reads should not restart the pending delay");
            assert!(reads >= 5);
            assert!(started.elapsed() >= throttle);
            if auth_only {
                assert!(matches!(admitted.as_slice(), [auth]
                    if !auth.replay && auth.notice.is_some() && matches!(&auth.request, Request::Auth(_))));
            } else {
                assert!(matches!(admitted.as_slice(), [subscribe, unsubscribe]
                    if subscribe.replay && matches!(&subscribe.request, Request::Subscribe(_))
                        && !unsubscribe.replay && unsubscribe.notice.is_some()
                        && matches!(&unsubscribe.request, Request::Unsubscribe(_))));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn redirected_auth_does_not_block_keepalive_with_a_later_control() {
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store_scope("shared")
            .set_authentication_method(Some("test".into()))
            .set_keep_alive(1)
            .set_pending_throttle(Duration::from_secs(10));
        let (client, mut eventloop) = crate::AsyncClient::builder(options).build();
        let callback_client = client.clone();
        eventloop
            .options
            .set_redirect_policy(crate::RedirectPolicy::new(
                std::num::NonZeroUsize::new(1).unwrap(),
                move |context| {
                    callback_client.try_reauth_tracked(None).unwrap();
                    RedirectDecision::follow(
                        RedirectTargetProfile::isolated(
                            context.references[0].clone(),
                            Transport::tcp(),
                        )
                        .unwrap()
                        .client_id(RedirectClientId::Reuse)
                        .session(RedirectSession::Reuse {
                            store_scope: "shared".into(),
                        })
                        .reuse_authentication(Default::default()),
                    )
                },
            ));
        mark_local_session(&mut eventloop);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );
        assert!(matches!(
            eventloop
                .complete_server_redirect(outcome, true)
                .await
                .unwrap(),
            Event::Redirect(_)
        ));
        assert!(
            eventloop
                .active_redirect
                .as_ref()
                .unwrap()
                .session_preserved
        );
        assert_eq!(eventloop.pending.len(), 1);
        assert!(matches!(eventloop.pending.front(), Some(envelope)
            if !envelope.replay && envelope.notice.is_some() && matches!(envelope.request, Request::Auth(_))));
        let _unsubscribe = client.try_unsubscribe_tracked("hello/world").unwrap();

        let (socket, mut peer) = tokio::io::duplex(1024);
        eventloop.network = Some(Network::new(socket, Some(1024)));
        eventloop.next_poll_source = PollSource::default();
        eventloop.keepalive_timeout = Some(Box::pin(time::sleep(Duration::from_secs(1))));
        let event = time::timeout(Duration::from_millis(1500), eventloop.select())
            .await
            .expect("keepalive should run while AUTH is throttled")
            .unwrap();
        assert!(matches!(event, Event::Outgoing(Outgoing::PingReq)));
        let mut bytes = [0u8; 2];
        peer.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, [0xc0, 0x00]);
        assert_eq!(eventloop.pending.len(), 2);
        assert!(matches!(eventloop.pending.front(), Some(envelope)
            if matches!(&envelope.request, Request::Auth(_))));
        assert!(matches!(eventloop.pending.back(), Some(envelope)
            if envelope.notice.is_some() && matches!(&envelope.request, Request::Unsubscribe(_))));
    }

    #[test]
    fn queued_graceful_disconnect_prevents_following_a_connack_redirect() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let (mut eventloop, _request_tx, control_tx, _immediate_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(1),
            );
        control_tx
            .try_send(RequestEnvelope::plain(Request::Disconnect(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .unwrap();

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("temporary.example"),
            )),
            Err(ConnectionError::RequestsDone)
        ));
        assert!(eventloop.disconnect_complete);
        assert!(eventloop.active_redirect.is_none());
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[test]
    fn queued_immediate_disconnect_prevents_following_a_connack_redirect() {
        let policy_calls = Arc::new(Mutex::new(0));
        let captured_policy_calls = policy_calls.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), move |context| {
                *captured_policy_calls.lock().unwrap() += 1;
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let (mut eventloop, _request_tx, _control_tx, immediate_tx) =
            EventLoop::new_for_async_client_with_capacity(
                options,
                RequestChannelCapacity::Bounded(1),
            );
        immediate_tx
            .try_send(RequestEnvelope::plain(Request::DisconnectNow(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .unwrap();

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("temporary.example"),
            )),
            Err(ConnectionError::RequestsDone)
        ));
        assert_eq!(*policy_calls.lock().unwrap(), 0);
        assert!(eventloop.immediate_disconnect_rx.is_empty());
        assert!(eventloop.disconnect_complete);
        assert!(eventloop.active_redirect.is_none());
        assert_eq!(eventloop.redirect_attempts, 0);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[tokio::test]
    async fn active_graceful_disconnect_prevents_following_a_server_redirect() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            Some(Duration::from_secs(10)),
        ));

        assert!(matches!(
            eventloop
                .complete_server_redirect(
                    redirect_outcome(
                        RedirectReason::UseAnotherServer,
                        RedirectSource::Disconnect,
                        Some("temporary.example"),
                    ),
                    true,
                )
                .await,
            Err(ConnectionError::RequestsDone)
        ));
        assert!(eventloop.disconnect_complete);
        assert!(eventloop.pending_disconnect.is_none());
        assert!(eventloop.active_redirect.is_none());
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[tokio::test]
    async fn redirect_disconnect_fails_active_reauthentication_as_redirected() {
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_authentication_method(Some("test-method".to_owned()));
        let mut eventloop = EventLoop::new(options, 1);
        let (notice_tx, notice) = AuthNoticeTx::new();
        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Auth(Auth::new(AuthReasonCode::ReAuthenticate, None)),
                Some(TrackedNoticeTx::Auth(notice_tx)),
            )
            .unwrap();

        assert!(matches!(
            eventloop
                .complete_server_redirect(
                    redirect_outcome(
                        RedirectReason::ServerMoved,
                        RedirectSource::Disconnect,
                        Some("backup.example"),
                    ),
                    true,
                )
                .await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Disabled,
                ..
            }))
        ));
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            crate::notice::AuthNoticeError::Redirected
        );
    }

    #[test]
    fn accepted_redirect_is_observable_and_isolates_connection_identity() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "localhost");
        options
            .set_credentials("user", "secret")
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store_scope("primary")
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        let (notice_tx, notice) = PublishNoticeTx::new();
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(
                Publish::new("pending", QoS::AtLeastOnce, vec![1], None),
                notice_tx,
            ));
        let outcome = redirect_outcome(
            RedirectReason::ServerMoved,
            RedirectSource::Disconnect,
            Some("backup.example:8883 other.example"),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome)
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("backup.example", 8883))
        );
        assert!(eventloop.options.client_id().is_empty());
        assert!(matches!(eventloop.options.auth(), crate::ConnectAuth::None));
        assert!(eventloop.options.clean_start());
        assert_eq!(eventloop.options.session_expiry_interval(), Some(0));
        assert!(eventloop.options.session_store().is_none());
        assert_eq!(eventloop.redirect_attempts, 1);
        assert_eq!(notice.wait(), Err(PublishNoticeError::Redirected));
    }

    #[test]
    fn redirect_policy_rejection_loop_and_attempt_limit_are_structured() {
        let reject = crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |_| {
            RedirectDecision::Reject
        });
        let mut rejected_options = MqttOptions::new("client", "localhost");
        rejected_options.set_redirect_policy(reject);
        let mut rejected = EventLoop::new(rejected_options, 1);
        assert!(matches!(
            rejected.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("backup.example")
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Rejected,
                ..
            }))
        ));

        let follow =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "localhost");
        options.set_redirect_policy(follow);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("backup.example"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("third.example")
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::AttemptLimit,
                ..
            }))
        ));

        let follow =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "localhost");
        options.set_redirect_policy(follow);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("backup.example"),
            ))
            .unwrap();
        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("localhost")
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Loop,
                ..
            }))
        ));
    }

    #[test]
    fn every_hop_in_an_isolated_redirect_chain_applies_its_target_profile() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("first-hop.example:1884"),
            ))
            .unwrap();
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("first-hop.example", 1884))
        );

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("second-hop.example:1885"),
            ))
            .unwrap();
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("second-hop.example", 1885))
        );
        assert_eq!(eventloop.redirect_attempts, 2);
        assert_eq!(eventloop.redirect_visited.len(), 3);
        assert_eq!(
            eventloop
                .active_redirect
                .as_ref()
                .unwrap()
                .previous_options
                .broker()
                .tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(
            !eventloop
                .active_redirect
                .as_ref()
                .unwrap()
                .session_preserved
        );
    }

    #[tokio::test]
    async fn redirect_after_uncommitted_server_moved_restores_the_original_target() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_socket_connector(|_host, _network_options| async {
                Err::<tokio::io::DuplexStream, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "target unavailable",
                ))
            });
        let mut eventloop = EventLoop::new(options, 1);

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("permanent.example"),
            ))
            .unwrap();
        let temporary = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("temporary.example"),
        );
        eventloop
            .handle_redirect_outcome(temporary.clone())
            .unwrap();

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome,
                failure: RedirectFailure::FollowFailed(source),
            }) if outcome == temporary && matches!(*source, ConnectionError::Io(_))
        ));
        let diagnostics = eventloop.take_last_redirect_diagnostics().unwrap();
        assert_eq!(diagnostics.attempts, 2);
        assert_eq!(diagnostics.visited_endpoints, 3);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());
    }

    #[tokio::test]
    async fn server_moved_after_temporary_hop_restores_the_original_target_on_failure() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_socket_connector(|_host, _network_options| async {
                Err::<tokio::io::DuplexStream, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "target unavailable",
                ))
            });
        let mut eventloop = EventLoop::new(options, 1);

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("temporary.example"),
            ))
            .unwrap();
        let permanent = redirect_outcome(
            RedirectReason::ServerMoved,
            RedirectSource::ConnAck,
            Some("permanent.example"),
        );
        eventloop
            .handle_redirect_outcome(permanent.clone())
            .unwrap();

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome,
                failure: RedirectFailure::FollowFailed(source),
            }) if outcome == permanent && matches!(*source, ConnectionError::Io(_))
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());
    }

    #[test]
    fn invalid_and_unsupported_redirect_targets_are_structured() {
        let follow =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "localhost");
        options.set_redirect_policy(follow.clone());
        let mut eventloop = EventLoop::new(options, 1);

        for (reference, expected) in [
            (None, crate::RedirectReferenceError::Missing),
            (
                Some("ftp://backup.example"),
                crate::RedirectReferenceError::UnsupportedScheme("ftp".to_owned()),
            ),
            (
                Some("backup.example:0"),
                crate::RedirectReferenceError::InvalidPort,
            ),
        ] {
            assert!(matches!(
                eventloop.handle_redirect_outcome(redirect_outcome(
                    RedirectReason::UseAnotherServer,
                    RedirectSource::ConnAck,
                    reference,
                )),
                Err(ConnectionError::Redirect(RedirectError {
                    failure: RedirectFailure::InvalidReference(actual),
                    ..
                })) if actual == expected
            ));
        }

        drop(follow);
    }

    #[test]
    fn srv_redirect_targets_remain_unresolved_before_the_next_poll() {
        let policy =
            crate::RedirectPolicy::try_new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                Ok(RedirectDecision::follow(RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::tcp(),
                )?))
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("primary.example", 2883));
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome)
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 2883))
        );
        assert_eq!(eventloop.redirect_attempts, 1);
        assert!(matches!(
            eventloop
                .active_redirect
                .as_ref()
                .and_then(|active| active.srv.as_ref()),
            Some(SrvRedirectState::Unresolved { .. })
        ));
    }

    #[tokio::test]
    async fn srv_redirect_resolves_after_event_and_exhausts_targets_by_priority() {
        let lookups = Arc::new(Mutex::new(Vec::new()));
        let lookup_log = lookups.clone();
        let resolver = crate::SrvResolver::new(move |owner| {
            lookup_log.lock().unwrap().push(owner);
            async {
                Ok(vec![
                    crate::SrvRecord {
                        priority: 20,
                        weight: 0,
                        port: 2222,
                        target: "second.example.".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 10,
                        weight: 0,
                        port: 1111,
                        target: "FIRST.EXAMPLE".to_owned(),
                    },
                ])
            }
        });
        let dials = Arc::new(Mutex::new(Vec::new()));
        let dial_log = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(resolver)
            .set_socket_connector(move |endpoint, _| {
                dial_log.lock().unwrap().push(endpoint);
                async {
                    Err::<tokio::io::DuplexStream, _>(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "scripted target failure",
                    ))
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_MQTT._TCP.Example.COM."),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome.clone())
        );
        assert!(lookups.lock().unwrap().is_empty());

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::SrvTargetsExhausted { attempted: 2, .. },
            }) if actual == outcome
        ));
        let diagnostics = eventloop.take_last_redirect_diagnostics().unwrap();
        assert_eq!(diagnostics.attempts, 1);
        assert_eq!(diagnostics.visited_endpoints, 3);
        assert_eq!(diagnostics.srv_candidate_index, Some(2));
        assert_eq!(diagnostics.srv_candidate_count, Some(2));
        assert_eq!(
            *lookups.lock().unwrap(),
            vec!["_mqtt._tcp.example.com.".to_owned()]
        );
        assert_eq!(
            *dials.lock().unwrap(),
            vec![
                "first.example:1111".to_owned(),
                "second.example:2222".to_owned()
            ]
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[tokio::test]
    async fn srv_redirect_stops_on_terminal_transport_failure_and_preserves_its_source() {
        let dials = Arc::new(Mutex::new(Vec::new()));
        let dial_log = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![
                    crate::SrvRecord {
                        priority: 0,
                        weight: 0,
                        port: 1883,
                        target: "first.example".into(),
                    },
                    crate::SrvRecord {
                        priority: 1,
                        weight: 0,
                        port: 1883,
                        target: "backup.example".into(),
                    },
                ])
            }))
            .set_socket_connector(move |endpoint, _| {
                dial_log.lock().unwrap().push(endpoint);
                async {
                    Err::<tokio::io::DuplexStream, _>(
                        crate::TerminalTransportError::new(io::Error::from_raw_os_error(12))
                            .into_io(),
                    )
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );
        eventloop.handle_redirect_outcome(outcome.clone()).unwrap();
        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            &error,
            ConnectionError::Redirect(RedirectError { outcome: actual, failure: RedirectFailure::FollowFailed(_), })
                if *actual == outcome
        ));
        assert_eq!(
            crate::TerminalTransportError::find(&error)
                .unwrap()
                .get_ref()
                .raw_os_error(),
            Some(12)
        );
        assert_eq!(*dials.lock().unwrap(), ["first.example:1883"]);
        let diagnostics = eventloop.take_last_redirect_diagnostics().unwrap();
        assert_eq!(diagnostics.srv_candidate_index, Some(1));
        assert_eq!(diagnostics.srv_candidate_count, Some(2));
        assert_eq!(diagnostics.visited_endpoints, 2);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[tokio::test]
    async fn srv_connack_refusal_does_not_advance_to_another_target() {
        let dials = Arc::new(Mutex::new(Vec::new()));
        let dial_log = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![
                    crate::SrvRecord {
                        priority: 10,
                        weight: 0,
                        port: 1883,
                        target: "first.example".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 20,
                        weight: 0,
                        port: 1883,
                        target: "second.example".to_owned(),
                    },
                ])
            }))
            .set_socket_connector(move |endpoint, _| {
                dial_log.lock().unwrap().push(endpoint);
                async move {
                    let (client, mut peer) = tokio::io::duplex(1024);
                    tokio::spawn(async move {
                        let _ = read_packet_bytes(&mut peer).await;
                        let connack = ConnAck {
                            session_present: false,
                            code: ConnectReturnCode::NotAuthorized,
                            properties: None,
                        };
                        let mut encoded = BytesMut::new();
                        connack.write(&mut encoded).unwrap();
                        peer.write_all(&encoded).await.unwrap();
                    });
                    Ok(client)
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );
        eventloop.handle_redirect_outcome(outcome.clone()).unwrap();

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::FollowFailed(source),
                ..
            }) if matches!(*source, ConnectionError::ConnectionRefused(ConnectReturnCode::NotAuthorized))
        ));
        assert_eq!(*dials.lock().unwrap(), vec!["first.example:1883"]);
    }

    #[tokio::test]
    async fn successful_server_moved_srv_target_commits_without_trying_backups() {
        let dials = Arc::new(Mutex::new(Vec::new()));
        let dial_log = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap()
                    .client_id(RedirectClientId::Reuse),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![
                    crate::SrvRecord {
                        priority: 10,
                        weight: 0,
                        port: 1884,
                        target: "preferred.example".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 20,
                        weight: 0,
                        port: 2884,
                        target: "backup.example".to_owned(),
                    },
                ])
            }))
            .set_socket_connector(move |endpoint, _| {
                dial_log.lock().unwrap().push(endpoint);
                async move {
                    let (client, mut peer) = tokio::io::duplex(1024);
                    tokio::spawn(async move {
                        let _ = read_packet_bytes(&mut peer).await;
                        let connack = ConnAck {
                            session_present: false,
                            code: ConnectReturnCode::Success,
                            properties: None,
                        };
                        let mut encoded = BytesMut::new();
                        connack.write(&mut encoded).unwrap();
                        peer.write_all(&encoded).await.unwrap();
                    });
                    Ok(client)
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        assert_eq!(eventloop.establish_connection().await.unwrap(), None);
        assert_eq!(*dials.lock().unwrap(), vec!["preferred.example:1884"]);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("preferred.example", 1884))
        );
        assert!(eventloop.active_redirect.is_none());
    }

    #[tokio::test]
    async fn srv_diagnostics_report_the_installed_candidate() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![crate::SrvRecord {
                    priority: 0,
                    weight: 0,
                    port: 1884,
                    target: "BROKER.EXAMPLE.".to_owned(),
                }])
            }));
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_MQTT._TCP.Example.COM."),
            ))
            .unwrap();

        eventloop.resolve_active_srv().await.unwrap();
        let diagnostics = eventloop.diagnostics().redirect;
        assert_eq!(
            diagnostics.srv_owner.as_deref(),
            Some("_mqtt._tcp.example.com")
        );
        assert_eq!(diagnostics.srv_candidate_index, Some(1));
        assert_eq!(diagnostics.srv_candidate_count, Some(1));
        assert_eq!(
            diagnostics.srv_current_target.as_deref(),
            Some("broker.example:1884")
        );
    }

    #[tokio::test]
    async fn srv_candidate_failover_applies_redirect_isolation_once() {
        let policy_calls = Arc::new(Mutex::new(0));
        let captured_policy_calls = policy_calls.clone();
        let resolver_calls = Arc::new(Mutex::new(0));
        let captured_resolver_calls = resolver_calls.clone();
        let store = CapturingSessionStore::new();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), move |context| {
                *captured_policy_calls.lock().unwrap() += 1;
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("origin-client", "primary.example");
        options
            .set_credentials("origin-user", "origin-secret")
            .set_authentication_method(Some("origin-auth".to_owned()))
            .set_authentication_data(Some(bytes::Bytes::from_static(b"origin-auth-data")))
            .set_auth_manager(Arc::new(Mutex::new(StaticAuthManager {
                response: Ok(None),
            })))
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store)
            .set_session_store_scope("origin-scope")
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(move |_| {
                *captured_resolver_calls.lock().unwrap() += 1;
                async {
                    Ok(vec![
                        crate::SrvRecord {
                            priority: 10,
                            weight: 0,
                            port: 1884,
                            target: "first.example".to_owned(),
                        },
                        crate::SrvRecord {
                            priority: 20,
                            weight: 0,
                            port: 1885,
                            target: "second.example".to_owned(),
                        },
                    ])
                }
            }));
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        let (notice_tx, notice) = PublishNoticeTx::new();
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(
                Publish::new("origin/pending", QoS::AtLeastOnce, vec![1], None),
                notice_tx,
            ));
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome)
        );
        assert_eq!(
            notice.wait_async().await,
            Err(PublishNoticeError::Redirected)
        );
        eventloop.resolve_active_srv().await.unwrap();
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("first.example", 1884))
        );
        assert!(eventloop.install_next_srv_candidate());
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("second.example", 1885))
        );
        assert_eq!(*policy_calls.lock().unwrap(), 1);
        assert_eq!(*resolver_calls.lock().unwrap(), 1);
        assert_eq!(eventloop.redirect_attempts, 1);
        assert!(eventloop.options.client_id().is_empty());
        assert!(matches!(eventloop.options.auth(), crate::ConnectAuth::None));
        assert!(eventloop.options.authentication_method().is_none());
        assert!(eventloop.options.authentication_data().is_none());
        assert!(eventloop.options.authenticator().is_none());
        assert!(eventloop.options.session_store().is_none());
        assert!(eventloop.options.session_store_scope().is_empty());
        assert!(eventloop.options.clean_start());
        assert_eq!(eventloop.options.session_expiry_interval(), Some(0));
    }

    #[cfg(any(feature = "http-proxy", feature = "socks-proxy"))]
    #[test]
    fn isolated_srv_profile_clears_proxy_credentials_unless_explicitly_reused() {
        #[cfg(feature = "http-proxy")]
        let proxy = crate::Proxy::http("proxy.example", 8080)
            .with_credentials("proxy-user", "proxy-secret");
        #[cfg(all(not(feature = "http-proxy"), feature = "socks-proxy"))]
        let proxy = crate::Proxy::socks5("proxy.example", 1080)
            .with_credentials("proxy-user", "proxy-secret");
        let make_policy = |reuse_network_credentials| {
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), move |context| {
                let profile = RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::tcp(),
                )
                .unwrap();
                RedirectDecision::follow(if reuse_network_credentials {
                    profile.reuse_network_credentials()
                } else {
                    profile
                })
            })
        };

        for (reuse, expected_proxy) in [(false, false), (true, true)] {
            let mut options = MqttOptions::new("client", "primary.example");
            options
                .set_proxy(proxy.clone())
                .set_redirect_policy(make_policy(reuse));
            let mut eventloop = EventLoop::new(options, 1);
            eventloop
                .handle_redirect_outcome(redirect_outcome(
                    RedirectReason::UseAnotherServer,
                    RedirectSource::ConnAck,
                    Some("_mqtt._tcp.example.com"),
                ))
                .unwrap();
            assert_eq!(eventloop.options.proxy().is_some(), expected_proxy);
        }
    }

    #[cfg(feature = "websocket")]
    #[test]
    fn isolated_srv_profile_clears_websocket_request_modifiers() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_fallible_request_modifier(|request| async move { Ok::<_, io::Error>(request) })
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();
        assert!(eventloop.options.request_modifier.is_none());
        assert!(eventloop.options.fallible_request_modifier.is_none());

        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_request_modifier(|request| async move { request })
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();
        assert!(eventloop.options.request_modifier.is_none());
        assert!(eventloop.options.fallible_request_modifier.is_none());
    }

    #[tokio::test]
    async fn duplicate_and_direct_alias_srv_candidates_are_skipped() {
        let dials = Arc::new(Mutex::new(Vec::new()));
        let captured_dials = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![
                    crate::SrvRecord {
                        priority: 10,
                        weight: 0,
                        port: 1884,
                        target: "DIRECT.EXAMPLE.".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 20,
                        weight: 0,
                        port: 1884,
                        target: "direct.example".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 30,
                        weight: 0,
                        port: 1885,
                        target: "unique.example.".to_owned(),
                    },
                    crate::SrvRecord {
                        priority: 40,
                        weight: 0,
                        port: 1885,
                        target: "UNIQUE.EXAMPLE".to_owned(),
                    },
                ])
            }))
            .set_socket_connector(move |endpoint, _| {
                captured_dials.lock().unwrap().push(endpoint);
                async {
                    Err::<tokio::io::DuplexStream, _>(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "scripted failure",
                    ))
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("direct.example:1884"),
            ))
            .unwrap();
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::SrvTargetsExhausted { attempted: 1, .. },
                ..
            }))
        ));
        assert_eq!(*dials.lock().unwrap(), vec!["unique.example:1885"]);
    }

    #[tokio::test]
    async fn established_temporary_srv_redirect_restores_exact_origin_session() {
        let store = CapturingSessionStore::new();
        let (peer_tx, peer_rx) = flume::bounded(1);
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("origin-client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone())
            .set_session_store_scope("origin-scope")
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![crate::SrvRecord {
                    priority: 0,
                    weight: 0,
                    port: 1884,
                    target: "temporary.example".to_owned(),
                }])
            }))
            .set_socket_connector(move |endpoint, _| {
                let peer_tx = peer_tx.clone();
                async move {
                    assert_eq!(endpoint, "temporary.example:1884");
                    let (client, peer) = tokio::io::duplex(1024);
                    peer_tx.send(peer).unwrap();
                    Ok(client)
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.state.last_pkid = 7;
        let mut replay = Publish::new("origin/replay", QoS::AtLeastOnce, vec![1], None);
        replay.pkid = 7;
        eventloop
            .pending
            .push_back(RequestEnvelope::plain_replay(Request::Publish(replay)));
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _ = read_packet_bytes(&mut peer).await;
            let mut encoded = BytesMut::new();
            ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: Some(ConnAckProperties {
                    assigned_client_identifier: Some("temporary-client".to_owned()),
                    ..build_connack_with_receive_max(10).properties.unwrap()
                }),
            }
            .write(&mut encoded)
            .unwrap();
            peer.write_all(&encoded).await.unwrap();
            drop(peer);
        });

        assert_eq!(eventloop.establish_connection().await.unwrap(), None);
        assert!(eventloop.active_redirect.as_ref().unwrap().established);
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {}
                Err(ConnectionError::MqttState(StateError::ConnectionAborted)) => break,
                other => panic!("unexpected temporary redirect result: {other:?}"),
            }
        }
        broker.await.unwrap();
        assert_eq!(eventloop.options.client_id(), "origin-client");
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert_eq!(eventloop.options.session_store_scope(), "origin-scope");
        assert!(eventloop.options.session_store().is_some());
        assert_eq!(eventloop.state.last_pkid, 0);
        assert_eq!(eventloop.pending.len(), 1);
        assert!(eventloop.has_local_session_state());
        eventloop.reconcile_connack_session(true).unwrap();
    }

    #[tokio::test]
    async fn cancelled_srv_lookup_remains_unresolved_and_retries() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = crate::SrvResolver::new({
            let entered = entered.clone();
            let release = release.clone();
            let calls = calls.clone();
            move |_| {
                let entered = entered.clone();
                let release = release.clone();
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(vec![crate::SrvRecord {
                        priority: 0,
                        weight: 0,
                        port: 1883,
                        target: "broker.example".to_owned(),
                    }])
                }
            }
        });
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(resolver)
            .set_socket_connector(|_, _| async {
                Err::<tokio::io::DuplexStream, _>(io::Error::other("scripted"))
            });
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        let mut poll = Box::pin(eventloop.poll());
        tokio::select! {
            () = entered.notified() => {}
            result = &mut poll => panic!("lookup unexpectedly completed: {result:?}"),
        }
        drop(poll);
        assert!(matches!(
            eventloop
                .active_redirect
                .as_ref()
                .and_then(|active| active.srv.as_ref()),
            Some(SrvRedirectState::Unresolved { .. })
        ));

        release.notify_one();
        let error = eventloop.poll().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::SrvTargetsExhausted { attempted: 1, .. },
                ..
            })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn shutdown_queued_after_srv_redirect_event_prevents_lookup() {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = crate::SrvResolver::new({
            let calls = calls.clone();
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(Vec::new()) }
            }
        });
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(resolver);
        let (mut eventloop, _, _, immediate_tx) = EventLoop::new_for_async_client_with_capacity(
            options,
            RequestChannelCapacity::Bounded(1),
        );
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();
        immediate_tx
            .try_send(RequestEnvelope::plain(Request::DisconnectNow(
                Disconnect::new(DisconnectReasonCode::NormalDisconnection),
            )))
            .unwrap();

        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::RequestsDone)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn srv_lookup_failures_preserve_the_redirect_outcome_and_origin() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("primary.example", 2883));
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Err(crate::SrvLookupError::custom(io::Error::other(
                    "scripted resolver failure",
                )))
            }));
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );
        eventloop.handle_redirect_outcome(outcome.clone()).unwrap();

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::SrvLookup { source, .. },
            }) if actual == outcome
                && source.kind() == crate::SrvLookupErrorKind::Custom
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 2883))
        );
    }

    async fn srv_answer_failure(records: Vec<crate::SrvRecord>) -> RedirectFailure {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(move |_| {
                let records = records.clone();
                async move { Ok(records) }
            }));
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        match eventloop.establish_connection().await {
            Err(ConnectionError::Redirect(RedirectError { failure, .. })) => failure,
            result => panic!("expected a structured SRV answer failure, got {result:?}"),
        }
    }

    #[tokio::test]
    async fn srv_answer_failures_are_structured() {
        assert!(matches!(
            srv_answer_failure(vec![crate::SrvRecord {
                priority: 0,
                weight: 0,
                port: 0,
                target: ".".to_owned(),
            }])
            .await,
            RedirectFailure::SrvServiceUnavailable { .. }
        ));

        let oversized = (0..=MAX_SRV_TARGETS)
            .map(|index| crate::SrvRecord {
                priority: 0,
                weight: 0,
                port: 1883,
                target: format!("broker-{index}.example"),
            })
            .collect();
        assert!(matches!(
            srv_answer_failure(oversized).await,
            RedirectFailure::SrvAnswerTooLarge {
                count,
                max: MAX_SRV_TARGETS,
                ..
            } if count == MAX_SRV_TARGETS + 1
        ));

        assert!(matches!(
            srv_answer_failure(vec![crate::SrvRecord {
                priority: 0,
                weight: 0,
                port: 0,
                target: "invalid target".to_owned(),
            }])
            .await,
            RedirectFailure::SrvNoUsableTargets { rejected: 1, .. }
        ));
    }

    #[tokio::test]
    async fn srv_lookup_uses_the_connection_timeout() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_connect_timeout(Duration::ZERO)
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                futures_util::future::pending::<Result<Vec<crate::SrvRecord>, _>>().await
            }));
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::SrvLookupTimeout { .. },
                ..
            }))
        ));
    }

    #[cfg(not(feature = "system-srv-resolver"))]
    #[tokio::test]
    async fn srv_redirect_without_a_resolver_fails_after_the_redirect_event() {
        let dials = Arc::new(AtomicUsize::new(0));
        let dial_count = dials.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("primary.example", 2883));
        options
            .set_redirect_policy(policy)
            .set_socket_connector(move |_, _| {
                dial_count.fetch_add(1, Ordering::SeqCst);
                async { Err::<tokio::io::DuplexStream, _>(io::Error::other("unexpected dial")) }
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("_mqtt._tcp.example.com"),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome.clone())
        );
        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::SrvResolverUnavailable { ref owner },
            })) if actual == outcome && owner == "_mqtt._tcp.example.com"
        ));
        assert_eq!(dials.load(Ordering::SeqCst), 0);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 2883))
        );
    }

    #[tokio::test]
    async fn srv_candidate_matching_the_origin_is_reported_as_all_visited() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap(),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_srv_resolver(crate::SrvResolver::new(|_| async {
                Ok(vec![crate::SrvRecord {
                    priority: 0,
                    weight: 0,
                    port: 1883,
                    target: "PRIMARY.EXAMPLE.".to_owned(),
                }])
            }));
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("_mqtt._tcp.example.com"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::SrvAllTargetsVisited { .. },
                ..
            }))
        ));
    }

    #[test]
    fn host_only_tcp_redirect_uses_the_target_transport_default_port() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("primary.example", 2883));
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("tcp-target.example"),
            ))
            .unwrap();

        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("tcp-target.example", 1883))
        );
        assert!(
            eventloop
                .redirect_visited
                .contains(&"tcp://tcp-target.example:1883".to_owned())
        );
    }

    #[cfg(feature = "custom-tls")]
    #[test]
    fn host_only_tls_redirect_uses_the_target_transport_default_port() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        redirect_test_tls_transport(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("primary.example", 2883));
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("tls-target.example"),
            ))
            .unwrap();

        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("tls-target.example", 8883))
        );
        assert!(matches!(eventloop.options.transport(), Transport::Tls(_)));
        assert!(
            eventloop
                .redirect_visited
                .contains(&"tls://tls-target.example:8883".to_owned())
        );
    }

    #[cfg(feature = "custom-tls")]
    #[test]
    fn redirect_loop_identity_distinguishes_tcp_from_tls() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        redirect_test_tls_transport(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("broker.example", 1883));
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("broker.example:1883"),
        );

        assert_eq!(
            eventloop.handle_redirect_outcome(outcome.clone()).unwrap(),
            Event::Redirect(outcome)
        );
        assert_eq!(
            eventloop.redirect_visited,
            [
                "tcp://broker.example:1883".to_owned(),
                "tls://broker.example:1883".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn explicit_same_identity_session_reuse_preserves_pending_work_without_reloading() {
        for scope in [
            String::new(),
            "cluster-a".into(),
            "cluster\0a".into(),
            "a".repeat(65_536),
        ] {
            let store = ClearFailingSessionStore::new();
            let policy =
                crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                    RedirectDecision::follow(
                        RedirectTargetProfile::isolated(
                            context.references[0].clone(),
                            Transport::tcp(),
                        )
                        .expect("valid advertised redirect target")
                        .client_id(RedirectClientId::Reuse)
                        .session(RedirectSession::Reuse {
                            store_scope: context.store_scope.to_owned(),
                        }),
                    )
                });
            let mut options = MqttOptions::new("client", "primary.example");
            options
                .set_clean_start(false)
                .set_session_store(store.clone())
                .set_session_store_scope(scope.clone())
                .set_redirect_policy(policy);
            let mut eventloop = EventLoop::new(options, 1);
            mark_local_session(&mut eventloop);
            eventloop.session_store.loaded = true;
            eventloop
                .pending
                .push_back(RequestEnvelope::plain(Request::Publish(Publish::new(
                    "pending",
                    QoS::AtLeastOnce,
                    vec![1],
                    None,
                ))));

            eventloop
                .handle_redirect_outcome(redirect_outcome(
                    RedirectReason::ServerMoved,
                    RedirectSource::Disconnect,
                    Some("backup.example"),
                ))
                .unwrap();

            assert_eq!(eventloop.pending.len(), 1);
            assert_eq!(eventloop.options.client_id(), "client");
            assert_eq!(eventloop.options.session_store_scope(), scope);
            assert!(!eventloop.options.clean_start());
            assert!(eventloop.session_store.loaded);

            eventloop.load_persisted_session_if_needed().await.unwrap();
            assert_eq!(store.load_count(), 0);
            assert_eq!(eventloop.pending.len(), 1);
        }
    }

    #[test]
    fn ipv6_origin_and_redirect_reference_use_the_same_loop_key() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", crate::Broker::tcp("0:0:0:0:0:0:0:1", 1883));
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::Disconnect,
                Some("[::1]:1883"),
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Loop,
                ..
            }))
        ));
    }

    #[test]
    fn dns_root_dot_does_not_bypass_redirect_loop_detection() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "broker.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("broker.example."),
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Loop,
                ..
            }))
        ));
    }

    #[test]
    fn mqtt_uri_alias_does_not_bypass_authority_loop_detection() {
        let policy =
            crate::RedirectPolicy::try_new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                Ok(RedirectDecision::follow(RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::tcp(),
                )?))
            });
        let mut options = MqttOptions::new("client", "broker.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("mqtt://BROKER.EXAMPLE.:1883/"),
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Loop,
                ..
            }))
        ));
    }

    #[cfg(feature = "websocket")]
    #[test]
    fn websocket_loop_identity_normalizes_resource_names_but_keeps_distinct_queries() {
        let policy =
            crate::RedirectPolicy::try_new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                Ok(RedirectDecision::follow(RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::ws(),
                )?))
            });
        let broker = crate::Broker::websocket("ws://BROKER.EXAMPLE:80/a/./b?tenant=green").unwrap();
        let mut options = MqttOptions::new("client", broker);
        options.set_redirect_policy(policy.clone());
        let mut eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::Disconnect,
                Some("ws://broker.example/a/b?tenant=green"),
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Loop,
                ..
            }))
        ));

        let broker = crate::Broker::websocket("ws://broker.example/a/b?tenant=green").unwrap();
        let mut options = MqttOptions::new("client", broker);
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::Disconnect,
                Some("ws://broker.example/a/b?tenant=blue"),
            ))
            .unwrap();
        assert_eq!(
            eventloop.options.broker().websocket_url(),
            Some("ws://broker.example/a/b?tenant=blue")
        );
    }

    #[test]
    #[cfg(feature = "bounded-publish")]
    fn redirect_store_replacement_requires_publish_recovery_even_with_the_same_scope() {
        for replace_store in [false, true] {
            let origin: Arc<dyn crate::SessionStore> = Arc::new(CapturingSessionStore::new());
            let target: Arc<dyn crate::SessionStore> = if replace_store {
                Arc::new(CapturingSessionStore::new())
            } else {
                origin.clone()
            };
            let mut options = MqttOptions::new("origin", "primary.example");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store_scope("shared")
                .set_session_store_arc(origin);
            let (client, mut eventloop) = crate::AsyncClient::builder(options)
                .publish_budget(crate::PublishBudgetLimits {
                    max_outstanding: 1,
                    max_bytes: 64,
                })
                .build();
            eventloop.session_store.loaded = true;
            #[cfg(feature = "bounded-publish")]
            eventloop.finish_publish_recovery();
            let reference = crate::redirect::parse_server_references(Some("backup.example"))
                .unwrap()
                .remove(0);
            let profile = RedirectTargetProfile::isolated(reference, Transport::tcp())
                .unwrap()
                .client_id(RedirectClientId::Reuse)
                .session(RedirectSession::Reuse {
                    store_scope: "shared".into(),
                })
                .session_store_arc(target.clone());
            assert_eq!(eventloop.apply_redirect_profile(&profile), !replace_store);
            assert!(Arc::ptr_eq(
                &target,
                &eventloop.options.session_store().unwrap()
            ));
            assert_eq!(eventloop.session_store.loaded, !replace_store);
            let result =
                client.try_publish("a", "data", crate::PublishOptions::new(QoS::AtMostOnce));
            if replace_store {
                assert!(matches!(
                    result,
                    Err(crate::ClientError::PublishBudget {
                        reason: crate::PublishBudgetError::RecoveryPending,
                        ..
                    })
                ));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn invalid_or_expired_redirect_profiles_leave_origin_options_and_store_unchanged() {
        for expired in [false, true] {
            let origin = Arc::new(CapturingSessionStore::new());
            let target = Arc::new(CapturingSessionStore::new());
            let policy_store = target.clone();
            let policy = crate::RedirectPolicy::new(
                std::num::NonZeroUsize::new(1).unwrap(),
                move |context| {
                    let mut profile = RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap()
                    .client_id(RedirectClientId::Replace(
                        if expired { "target" } else { "bad\0id" }.into(),
                    ))
                    .session(RedirectSession::Reuse {
                        store_scope: "target".into(),
                    })
                    .session_store_arc(policy_store.clone());
                    if expired {
                        profile = profile
                            .decision_deadline(std::time::Instant::now() - Duration::from_secs(1));
                    }
                    RedirectDecision::follow(profile)
                },
            );
            let mut options = MqttOptions::new("origin", "primary.example");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store_scope("origin")
                .set_session_store_arc(origin.clone())
                .set_redirect_policy(policy);
            let mut eventloop = EventLoop::new(options, 1);
            let error = eventloop
                .handle_redirect_outcome(redirect_outcome(
                    RedirectReason::ServerMoved,
                    RedirectSource::ConnAck,
                    Some("backup.example"),
                ))
                .unwrap_err();
            let ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Target(crate::RedirectTargetError::Policy(failure)),
                ..
            }) = error
            else {
                panic!("typed policy validation failure")
            };
            assert_eq!(
                failure,
                if expired {
                    crate::RedirectPolicyFailure::Timeout
                } else {
                    crate::RedirectPolicyFailure::InvalidResponse
                }
            );
            assert_eq!(eventloop.options.client_id(), "origin");
            assert_eq!(eventloop.options.session_store_scope(), "origin");
            assert_eq!(
                eventloop.options.broker().tcp_address(),
                Some(("primary.example", 1883))
            );
            let origin: Arc<dyn crate::SessionStore> = origin;
            assert!(Arc::ptr_eq(
                &origin,
                &eventloop.options.session_store().unwrap()
            ));
            assert_eq!(Arc::strong_count(&target), 2);
            assert!(eventloop.active_redirect.is_none());
        }
    }

    #[test]
    fn shutdown_admitted_by_a_failing_redirect_callback_wins_before_applying_the_result() {
        let options = MqttOptions::new("origin", "primary.example");
        let (mut eventloop, _, _, immediate_tx) = EventLoop::new_for_async_client_with_capacity(
            options,
            RequestChannelCapacity::Bounded(1),
        );
        eventloop
            .options
            .set_redirect_policy(crate::RedirectPolicy::try_new(
                std::num::NonZeroUsize::new(1).unwrap(),
                move |_| {
                    immediate_tx
                        .try_send(RequestEnvelope::plain(Request::DisconnectNow(
                            Disconnect::new(DisconnectReasonCode::NormalDisconnection),
                        )))
                        .unwrap();
                    Err(crate::RedirectPolicyFailure::Callback.into())
                },
            ));
        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::ServerMoved,
                RedirectSource::ConnAck,
                Some("backup.example"),
            )),
            Err(ConnectionError::RequestsDone)
        ));
        assert!(eventloop.active_redirect.is_none());
    }

    #[test]
    fn fallible_redirect_policy_preserves_target_error() {
        let policy =
            crate::RedirectPolicy::try_new(std::num::NonZeroUsize::new(1).unwrap(), |_| {
                Err(crate::RedirectTargetError::NoTarget)
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);

        assert!(matches!(
            eventloop.handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("mqtt://backup.example"),
            )),
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::Target(crate::RedirectTargetError::NoTarget),
                ..
            }))
        ));
    }

    #[tokio::test]
    async fn checkpoint_failure_retains_redirect_for_retry() {
        let store = CapturingSessionStore::new();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone())
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;
        store.fail_next_save();
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );

        assert!(matches!(
            eventloop
                .complete_server_redirect(outcome.clone(), true)
                .await,
            Err(ConnectionError::SessionStore(_))
        ));
        assert!(matches!(
            &eventloop.pending_server_redirect,
            Some(PendingServerRedirect::Checkpoint(pending)) if pending == &outcome
        ));

        assert_eq!(eventloop.poll().await.unwrap(), Event::Redirect(outcome));
        assert!(eventloop.pending_server_redirect.is_none());
        assert_eq!(store.history().len(), 1);
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("backup.example", 1883))
        );
    }

    #[tokio::test]
    async fn post_connack_redirect_failure_restores_origin_and_preserves_redirect() {
        let (peer_tx, peer_rx) = flume::bounded(1);
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_socket_connector(move |_host, _network_options| {
                let peer_tx = peer_tx.clone();
                async move {
                    let (client, peer) = tokio::io::duplex(1024);
                    peer_tx.send(peer).unwrap();
                    Ok(client)
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::Disconnect,
            Some("backup.example"),
        );
        eventloop.handle_redirect_outcome(outcome.clone()).unwrap();

        let broker = tokio::spawn(async move {
            let mut peer = peer_rx.recv_async().await.unwrap();
            let _connect = read_packet_bytes(&mut peer).await;
            let mut connack = build_connack_with_receive_max(10);
            connack.session_present = true;
            connack
                .properties
                .as_mut()
                .unwrap()
                .assigned_client_identifier = Some("redirect-client".to_owned());
            let mut encoded = BytesMut::new();
            connack.write(&mut encoded).unwrap();
            peer.write_all(&encoded).await.unwrap();
        });

        let error = eventloop.establish_connection().await.unwrap_err();
        broker.await.unwrap();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::FollowFailed(source),
            }) if actual == outcome
                && matches!(*source, ConnectionError::SessionStateMismatch { .. })
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());
    }

    #[tokio::test]
    async fn redirected_connection_failure_preserves_redirect_and_restores_origin() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_redirect_policy(policy)
            .set_socket_connector(|_host, _network_options| async {
                Err::<tokio::io::DuplexStream, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "target unavailable",
                ))
            });
        let mut eventloop = EventLoop::new(options, 1);
        let outcome = redirect_outcome(
            RedirectReason::UseAnotherServer,
            RedirectSource::ConnAck,
            Some("backup.example"),
        );
        eventloop.handle_redirect_outcome(outcome.clone()).unwrap();

        let error = eventloop.establish_connection().await.unwrap_err();
        assert!(matches!(
            error,
            ConnectionError::Redirect(RedirectError {
                outcome: actual,
                failure: RedirectFailure::FollowFailed(source),
            }) if actual == outcome && matches!(*source, ConnectionError::Io(_))
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());
    }

    #[tokio::test]
    async fn fresh_redirect_target_can_checkpoint_after_a_move_or_in_its_own_scope() {
        for (reason, scope) in [
            (RedirectReason::ServerMoved, "origin"),
            (RedirectReason::UseAnotherServer, "target"),
        ] {
            let store = CapturingSessionStore::new();
            let mut options = MqttOptions::new("client", "primary.example");
            options
                .set_clean_start(false)
                .set_session_expiry_interval(Some(60))
                .set_session_store_scope("origin")
                .set_session_store(store.clone())
                .set_redirect_policy(crate::RedirectPolicy::new(
                    std::num::NonZeroUsize::new(1).unwrap(),
                    move |context| {
                        RedirectDecision::follow(
                            RedirectTargetProfile::isolated(
                                context.references[0].clone(),
                                Transport::tcp(),
                            )
                            .unwrap()
                            .client_id(RedirectClientId::Reuse)
                            .session(RedirectSession::Reuse {
                                store_scope: scope.into(),
                            }),
                        )
                    },
                ));
            let mut eventloop = EventLoop::new(options, 1);
            mark_local_session(&mut eventloop);
            eventloop
                .handle_redirect_outcome(redirect_outcome(
                    reason,
                    RedirectSource::Disconnect,
                    Some("target.example"),
                ))
                .unwrap();
            let connack = ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            };
            let reconciliation = eventloop
                .reconcile_connack_session_and_persisted_state(
                    &connack,
                    SessionLoad::Ready,
                    &mut None,
                )
                .await
                .unwrap();
            eventloop.record_established_redirect(reconciliation.resumed_local_session());
            eventloop.save_persisted_session().await.unwrap();
            assert!(store.current().is_some());
        }
    }

    #[test]
    fn rollback_keeps_the_origin_session_when_a_reuse_chain_turns_isolated() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(3).unwrap(), |context| {
                let reference = &context.references[0];
                let mut profile =
                    RedirectTargetProfile::isolated(reference.clone(), Transport::tcp()).unwrap();
                if reference.raw() == "shared.example" {
                    profile = profile.client_id(RedirectClientId::Reuse).session(
                        RedirectSession::Reuse {
                            store_scope: "shared".into(),
                        },
                    );
                }
                RedirectDecision::follow(profile)
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store_scope("shared")
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        let mut publish = Publish::new("origin/replay", QoS::AtLeastOnce, "origin", None);
        publish.pkid = 7;
        eventloop
            .pending
            .push_back(RequestEnvelope::plain_replay(Request::Publish(publish)));

        for target in ["shared.example", "isolated.example", "another.example"] {
            eventloop
                .handle_redirect_outcome(redirect_outcome(
                    RedirectReason::UseAnotherServer,
                    RedirectSource::ConnAck,
                    Some(target),
                ))
                .unwrap();
        }
        eventloop.rollback_redirect().unwrap();
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        eventloop.reconcile_connack_session(true).unwrap();
        assert!(
            matches!(&eventloop.pending.front().unwrap().request, Request::Publish(p) if p.pkid == 7)
        );
    }

    #[tokio::test]
    async fn failed_temporary_isolated_redirect_restores_the_in_memory_origin_session() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_redirect_policy(policy)
            .set_socket_connector(|_host, _network_options| async {
                Err::<tokio::io::DuplexStream, _>(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "target unavailable",
                ))
            });
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.state.last_pkid = 7;
        let mut replay = Publish::new("origin/replay", QoS::AtLeastOnce, vec![1], None);
        replay.pkid = 7;
        eventloop
            .pending
            .push_back(RequestEnvelope::plain_replay(Request::Publish(replay)));

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("temporary.example"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::FollowFailed(_),
                ..
            }))
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert_eq!(eventloop.state.last_pkid, 0);
        assert_eq!(eventloop.pending.len(), 1);
        assert!(eventloop.has_local_session_state());
        eventloop.reconcile_connack_session(true).unwrap();
    }

    #[tokio::test]
    async fn disconnected_temporary_isolated_redirect_restores_the_in_memory_origin_session() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.state.last_pkid = 7;
        let mut replay = Publish::new("origin/replay", QoS::AtLeastOnce, vec![1], None);
        replay.pkid = 7;
        eventloop
            .pending
            .push_back(RequestEnvelope::plain_replay(Request::Publish(replay)));

        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("temporary.example"),
            ))
            .unwrap();
        eventloop.active_redirect.as_mut().unwrap().established = true;

        assert!(matches!(
            eventloop
                .handle_network_result(Err(ConnectionError::MqttState(
                    StateError::ConnectionAborted,
                )))
                .await,
            Err(ConnectionError::MqttState(StateError::ConnectionAborted))
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert_eq!(eventloop.state.last_pkid, 0);
        assert_eq!(eventloop.pending.len(), 1);
        assert!(eventloop.has_local_session_state());
        eventloop.reconcile_connack_session(true).unwrap();
    }

    #[tokio::test]
    async fn ipv6_redirect_brackets_the_direct_dial_address() {
        let attempted_endpoints = Arc::new(Mutex::new(Vec::new()));
        let captured_endpoints = attempted_endpoints.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy).set_socket_connector(
            move |endpoint, _network_options| {
                let captured_endpoints = captured_endpoints.clone();
                async move {
                    captured_endpoints.lock().unwrap().push(endpoint);
                    Err::<tokio::io::DuplexStream, _>(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "connection refused",
                    ))
                }
            },
        );
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::ConnAck,
                Some("[2001:db8::1]:1884"),
            ))
            .unwrap();

        assert!(matches!(
            eventloop.establish_connection().await,
            Err(ConnectionError::Redirect(RedirectError {
                failure: RedirectFailure::FollowFailed(_),
                ..
            }))
        ));
        assert_eq!(
            attempted_endpoints.lock().unwrap().as_slice(),
            ["[2001:db8::1]:1884"]
        );
    }

    #[tokio::test]
    async fn temporary_isolated_target_work_fails_as_redirected_on_origin_restore() {
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options.set_redirect_policy(policy);
        let mut eventloop = EventLoop::new(options, 1);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("temporary.example"),
            ))
            .unwrap();
        eventloop.active_redirect.as_mut().unwrap().established = true;
        let (notice_tx, notice) = PublishNoticeTx::new();
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(
                Publish::new("temporary/work", QoS::AtLeastOnce, vec![1], None),
                notice_tx,
            ));

        assert!(matches!(
            eventloop
                .handle_network_result(Err(ConnectionError::MqttState(
                    StateError::ConnectionAborted,
                )))
                .await,
            Err(ConnectionError::MqttState(StateError::ConnectionAborted))
        ));
        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Redirected
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
    }

    #[tokio::test]
    async fn public_clean_restores_an_established_temporary_redirect() {
        let attempted_endpoints = Arc::new(Mutex::new(Vec::new()));
        let captured_endpoints = attempted_endpoints.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target"),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_redirect_policy(policy)
            .set_socket_connector(move |endpoint, _network_options| {
                let captured_endpoints = captured_endpoints.clone();
                async move {
                    captured_endpoints.lock().unwrap().push(endpoint);
                    Err::<tokio::io::DuplexStream, _>(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "connection refused",
                    ))
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("temporary.example"),
            ))
            .unwrap();
        eventloop.active_redirect.as_mut().unwrap().established = true;
        let (notice_tx, notice) = PublishNoticeTx::new();
        eventloop
            .pending
            .push_back(RequestEnvelope::tracked_publish(
                Publish::new("temporary/work", QoS::AtLeastOnce, vec![1], None),
                notice_tx,
            ));

        eventloop.clean();

        assert_eq!(
            notice.wait_async().await.unwrap_err(),
            PublishNoticeError::Redirected
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());
        assert!(eventloop.has_local_session_state());
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::Io(_))
        ));
        assert_eq!(
            attempted_endpoints.lock().unwrap().as_slice(),
            ["primary.example:1883"]
        );
    }

    #[tokio::test]
    async fn temporary_target_checkpoint_failure_restores_origin_before_next_poll() {
        let store = CapturingSessionStore::new();
        let attempted_endpoints = Arc::new(Mutex::new(Vec::new()));
        let captured_endpoints = attempted_endpoints.clone();
        let policy =
            crate::RedirectPolicy::new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
                RedirectDecision::follow(
                    RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .expect("valid advertised redirect target")
                    .client_id(RedirectClientId::Reuse)
                    .session(RedirectSession::Reuse {
                        store_scope: "cluster-a".to_owned(),
                    }),
                )
            });
        let mut options = MqttOptions::new("client", "primary.example");
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(60))
            .set_session_store(store.clone())
            .set_session_store_scope("cluster-a")
            .set_redirect_policy(policy)
            .set_socket_connector(move |endpoint, _network_options| {
                let captured_endpoints = captured_endpoints.clone();
                async move {
                    captured_endpoints.lock().unwrap().push(endpoint);
                    Err::<tokio::io::DuplexStream, _>(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "connection refused",
                    ))
                }
            });
        let mut eventloop = EventLoop::new(options, 1);
        mark_local_session(&mut eventloop);
        eventloop.session_store.loaded = true;
        eventloop
            .handle_redirect_outcome(redirect_outcome(
                RedirectReason::UseAnotherServer,
                RedirectSource::Disconnect,
                Some("temporary.example"),
            ))
            .unwrap();
        eventloop.active_redirect.as_mut().unwrap().established = true;
        store.fail_next_save();

        assert!(matches!(
            eventloop
                .handle_network_result(Err(ConnectionError::MqttState(
                    StateError::ConnectionAborted,
                )))
                .await,
            Err(ConnectionError::SessionStore(_))
        ));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("primary.example", 1883))
        );
        assert!(eventloop.active_redirect.is_none());

        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::Io(_))
        ));
        assert_eq!(
            attempted_endpoints.lock().unwrap().as_slice(),
            ["primary.example:1883"]
        );
    }
}

#[cfg(not(feature = "ordered-shutdown"))]
impl EventLoop {
    /// Poll the event loop for the next MQTT event.
    ///
    /// Cancelling a pending asynchronous reauthentication transition fails the exchange and closes
    /// the connection. Subsequent polls deliver its queued events before the connection error.
    /// Cancelling a pending asynchronous redirect drops its future. The next poll
    /// honors admitted shutdown or session recovery. Otherwise it reports a
    /// redirect callback failure without retrying the decision.
    ///
    /// # Errors
    ///
    /// Returns connection, protocol, or request-processing errors encountered while polling.
    pub async fn poll(&mut self) -> Result<Event, ConnectionError> {
        self.attach_ack_tracking();
        self.poll_inner().await
    }
}

#[cfg(all(test, not(feature = "ordered-shutdown")))]
#[test]
fn ordinary_envelope_retains_baseline_layout() {
    #[allow(dead_code)]
    struct BaselineEnvelope {
        request: Request,
        notice: Option<TrackedNoticeTx>,
        replay: bool,
    }
    assert_eq!(
        std::mem::size_of::<RequestEnvelope>(),
        std::mem::size_of::<BaselineEnvelope>()
    );
    assert_eq!(
        std::mem::align_of::<RequestEnvelope>(),
        std::mem::align_of::<BaselineEnvelope>()
    );
}
