use tokio::sync::oneshot;

use crate::mqttbytes::QoS;
use crate::mqttbytes::v5::{
    PubAck, PubAckReason, PubComp, PubCompReason, PubRec, PubRecReason, SubAck,
    SubscribeReasonCode as V5SubscribeReasonCode, UnsubAck, UnsubAckReason as V5UnsubAckReason,
};
use crate::{AuthFailureReason, AuthOutcome};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeFailureReason {
    /// Message dropped due to session reset.
    SessionReset,
    /// Operation cannot cross an isolated broker redirect boundary.
    Redirected,
}

impl NoticeFailureReason {
    pub(crate) const fn publish_error(self) -> PublishNoticeError {
        match self {
            Self::SessionReset => PublishNoticeError::SessionReset,
            Self::Redirected => PublishNoticeError::Redirected,
        }
    }

    pub(crate) const fn subscribe_error(self) -> SubscribeNoticeError {
        match self {
            Self::SessionReset => SubscribeNoticeError::SessionReset,
            Self::Redirected => SubscribeNoticeError::Redirected,
        }
    }

    pub(crate) const fn unsubscribe_error(self) -> UnsubscribeNoticeError {
        match self {
            Self::SessionReset => UnsubscribeNoticeError::SessionReset,
            Self::Redirected => UnsubscribeNoticeError::Redirected,
        }
    }

    pub(crate) const fn auth_error(self) -> AuthNoticeError {
        match self {
            Self::SessionReset => AuthNoticeError::SessionReset,
            Self::Redirected => AuthNoticeError::Redirected,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishResult {
    Qos0Flushed,
    Qos1(PubAck),
    Qos2Completed(PubComp),
    /// A replayed PUBREL completed with `PacketIdentifierNotFound`, which MQTT 5 defines as a
    /// non-error during recovery.
    Qos2Recovered(PubComp),
    Qos2PubRecRejected(PubRec),
}

impl PublishResult {
    #[must_use]
    pub const fn qos(&self) -> QoS {
        match self {
            Self::Qos0Flushed => QoS::AtMostOnce,
            Self::Qos1(_) => QoS::AtLeastOnce,
            Self::Qos2Completed(_) | Self::Qos2Recovered(_) | Self::Qos2PubRecRejected(_) => {
                QoS::ExactlyOnce
            }
        }
    }
}

#[non_exhaustive]
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum PublishNoticeError {
    #[cfg(feature = "ordered-shutdown")]
    #[error("request discarded after ordered disconnect")]
    DiscardedAfterDisconnectBarrier,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request superseded by immediate disconnect")]
    ShutdownSupersededByImmediate,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request interrupted by shutdown; delivery may be ambiguous")]
    ShutdownInterrupted,

    #[error("event loop dropped notice sender")]
    Recv,
    #[error("message dropped due to session reset")]
    SessionReset,
    #[error("message dropped at an isolated broker redirect boundary")]
    Redirected,
    #[error("publish rejected because broker-only session resume has no local packet-id state")]
    BrokerOnlySessionResume,
    #[error("publish rejected because the broker does not support retained messages")]
    RetainNotSupported,
    #[error(
        "publish rejected because requested QoS {requested:?} exceeds the broker maximum {maximum:?}"
    )]
    QoSNotSupported { requested: QoS, maximum: QoS },
    #[error("publish with topic alias {0} cannot be replayed after reconnect")]
    TopicAliasReplayUnavailable(u16),
    #[error("publish topic alias {alias} is outside the active broker maximum {maximum}")]
    TopicAliasInvalid { alias: u16, maximum: u16 },
    #[error("publish topic alias {0} has no mapping on the active connection")]
    TopicAliasMappingUnavailable(u16),
    #[error("qos0 publish was not flushed to the network")]
    Qos0NotFlushed,
    #[error("session state could not be persisted before publish completion: {0}")]
    SessionPersistence(String),
    #[error("v5 puback returned non-success reason: {0:?}")]
    V5PubAck(PubAckReason),
    #[error("v5 pubrec returned non-success reason: {0:?}")]
    V5PubRec(PubRecReason),
    #[error("v5 pubcomp returned non-success reason: {0:?}")]
    V5PubComp(PubCompReason),
}

impl From<oneshot::error::RecvError> for PublishNoticeError {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Recv
    }
}

type PublishNoticeResult = Result<PublishResult, PublishNoticeError>;
type SubscribeNoticeResult = Result<SubAck, SubscribeNoticeError>;
type UnsubscribeNoticeResult = Result<UnsubAck, UnsubscribeNoticeError>;
type AuthNoticeResult = Result<AuthOutcome, AuthNoticeError>;

#[derive(Debug)]
struct NoticeRx<T, E>(oneshot::Receiver<Result<T, E>>);

impl<T, E> NoticeRx<T, E>
where
    E: From<oneshot::error::RecvError>,
{
    fn wait_blocking(self) -> Result<T, E> {
        self.0.blocking_recv()?
    }

    async fn wait_async(self) -> Result<T, E> {
        self.0.await?
    }
}

#[cfg(not(feature = "ordered-shutdown"))]
#[derive(Debug)]
struct NoticeTx<T, E>(oneshot::Sender<Result<T, E>>);

#[cfg(feature = "ordered-shutdown")]
#[derive(Debug)]
struct NoticeTx<T, E>(Option<oneshot::Sender<Result<T, E>>>);

impl<T, E> NoticeTx<T, E> {
    fn success(self, result: T) {
        #[cfg(not(feature = "ordered-shutdown"))]
        {
            _ = self.0.send(Ok(result));
        }

        #[cfg(feature = "ordered-shutdown")]
        if let Some(tx) = self.0 {
            _ = tx.send(Ok(result));
        }
    }

    fn error(self, err: E) {
        #[cfg(not(feature = "ordered-shutdown"))]
        {
            _ = self.0.send(Err(err));
        }

        #[cfg(feature = "ordered-shutdown")]
        if let Some(tx) = self.0 {
            _ = tx.send(Err(err));
        }
    }
}

fn notice_channel<T, E>() -> (NoticeTx<T, E>, NoticeRx<T, E>) {
    let (tx, rx) = oneshot::channel();
    #[cfg(not(feature = "ordered-shutdown"))]
    {
        (NoticeTx(tx), NoticeRx(rx))
    }
    #[cfg(feature = "ordered-shutdown")]
    {
        (NoticeTx(Some(tx)), NoticeRx(rx))
    }
}

/// Completion observer returned after a tracked publish is admitted.
///
/// Tracked publish calls report admission errors as [`crate::ClientError`].
/// Waiting on the notice reports failures before a protocol result as [`PublishNoticeError`].
/// [`Self::wait_completion`] and [`Self::wait_completion_async`] also convert broker
/// rejection results into errors. Dropping the notice leaves the admitted publish active.
#[derive(Debug)]
pub struct PublishNotice(oneshot::Receiver<PublishNoticePayload>);

#[cfg(feature = "bounded-publish")]
type PublishNoticePayload = PublishNoticeOutcome;
#[cfg(not(feature = "bounded-publish"))]
type PublishNoticePayload = PublishNoticeResult;

/// Native terminal result with conservative transmission history.
/// `possibly_transmitted=false` proves no packet was handed toward network output.
#[cfg(feature = "bounded-publish")]
#[derive(Debug)]
pub struct PublishNoticeOutcome {
    pub result: Result<PublishResult, PublishNoticeError>,
    pub possibly_transmitted: bool,
}

impl PublishNotice {
    /// Wait for the publish protocol result by blocking the current thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// publish fails before a protocol result is available.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait(self) -> PublishNoticeResult {
        #[cfg(feature = "bounded-publish")]
        {
            self.wait_outcome().result
        }
        #[cfg(not(feature = "bounded-publish"))]
        {
            self.0
                .blocking_recv()
                .unwrap_or(Err(PublishNoticeError::Recv))
        }
    }

    /// Wait for the publish protocol result asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// publish fails before a protocol result is available.
    pub async fn wait_async(self) -> PublishNoticeResult {
        #[cfg(feature = "bounded-publish")]
        {
            self.wait_outcome_async().await.result
        }
        #[cfg(not(feature = "bounded-publish"))]
        {
            self.0.await.unwrap_or(Err(PublishNoticeError::Recv))
        }
    }

    /// Wait for a native outcome, including whether transmission may have started.
    ///
    /// # Panics
    /// Panics if called in an async context.
    #[must_use]
    #[cfg(feature = "bounded-publish")]
    pub fn wait_outcome(self) -> PublishNoticeOutcome {
        self.0.blocking_recv().unwrap_or(PublishNoticeOutcome {
            result: Err(PublishNoticeError::Recv),
            possibly_transmitted: true,
        })
    }

    /// Await a native outcome. Dropping this observer never cancels admitted work.
    #[cfg(feature = "bounded-publish")]
    pub async fn wait_outcome_async(self) -> PublishNoticeOutcome {
        self.0.await.unwrap_or(PublishNoticeOutcome {
            result: Err(PublishNoticeError::Recv),
            possibly_transmitted: true,
        })
    }

    /// Wait for publish completion and map broker rejection reasons to
    /// completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the publish fails before a protocol result, or if the
    /// terminal protocol result reports a failing reason.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait_completion(self) -> Result<(), PublishNoticeError> {
        validate_v5_publish_completion(&self.wait()?)
    }

    /// Wait asynchronously for publish completion and map broker rejection
    /// reasons to completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the publish fails before a protocol result, or if the
    /// terminal protocol result reports a failing reason.
    pub async fn wait_completion_async(self) -> Result<(), PublishNoticeError> {
        validate_v5_publish_completion(&self.wait_async().await?)
    }
}

#[non_exhaustive]
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum SubscribeNoticeError {
    #[cfg(feature = "ordered-shutdown")]
    #[error("request discarded after ordered disconnect")]
    DiscardedAfterDisconnectBarrier,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request superseded by immediate disconnect")]
    ShutdownSupersededByImmediate,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request interrupted by shutdown; delivery may be ambiguous")]
    ShutdownInterrupted,

    #[error("event loop dropped notice sender")]
    Recv,
    #[error("message dropped due to session reset")]
    SessionReset,
    #[error("subscribe dropped at an isolated broker redirect boundary")]
    Redirected,
    #[error("subscribe rejected because broker-only session resume has no local packet-id state")]
    BrokerOnlySessionResume,
    #[error("subscribe rejected because the broker does not support wildcard subscriptions")]
    WildcardSubscriptionNotSupported,
    #[error("subscribe rejected because the broker does not support subscription identifiers")]
    SubscriptionIdentifiersNotSupported,
    #[error("subscribe rejected because the broker does not support shared subscriptions")]
    SharedSubscriptionNotSupported,
    #[error("session state could not be persisted before subscribe completion: {0}")]
    SessionPersistence(String),
    #[error("v5 suback returned failing reason codes: {0:?}")]
    V5SubAckFailure(Vec<V5SubscribeReasonCode>),
}

impl From<oneshot::error::RecvError> for SubscribeNoticeError {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Recv
    }
}

/// Wait handle returned by tracked subscribe APIs.
#[derive(Debug)]
pub struct SubscribeNotice(NoticeRx<SubAck, SubscribeNoticeError>);

impl SubscribeNotice {
    /// Wait for `SubAck` by blocking the current thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// subscribe fails before a `SubAck` is available.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait(self) -> SubscribeNoticeResult {
        self.0.wait_blocking()
    }

    /// Wait for `SubAck` asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// subscribe fails before a `SubAck` is available.
    pub async fn wait_async(self) -> SubscribeNoticeResult {
        self.0.wait_async().await
    }

    /// Wait for subscribe completion and treat failing `SubAck` return codes as
    /// completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe fails before `SubAck`, or if `SubAck`
    /// contains failing return codes.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait_completion(self) -> Result<(), SubscribeNoticeError> {
        validate_v5_suback_completion(&self.wait()?)
    }

    /// Wait asynchronously for subscribe completion and treat failing `SubAck`
    /// return codes as completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe fails before `SubAck`, or if `SubAck`
    /// contains failing return codes.
    pub async fn wait_completion_async(self) -> Result<(), SubscribeNoticeError> {
        validate_v5_suback_completion(&self.wait_async().await?)
    }
}

#[non_exhaustive]
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum UnsubscribeNoticeError {
    #[cfg(feature = "ordered-shutdown")]
    #[error("request discarded after ordered disconnect")]
    DiscardedAfterDisconnectBarrier,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request superseded by immediate disconnect")]
    ShutdownSupersededByImmediate,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request interrupted by shutdown; delivery may be ambiguous")]
    ShutdownInterrupted,

    #[error("event loop dropped notice sender")]
    Recv,
    #[error("message dropped due to session reset")]
    SessionReset,
    #[error("unsubscribe dropped at an isolated broker redirect boundary")]
    Redirected,
    #[error("unsubscribe rejected because broker-only session resume has no local packet-id state")]
    BrokerOnlySessionResume,
    #[error("session state could not be persisted before unsubscribe completion: {0}")]
    SessionPersistence(String),
    #[error("v5 unsuback returned failing reason codes: {0:?}")]
    V5UnsubAckFailure(Vec<V5UnsubAckReason>),
}

impl From<oneshot::error::RecvError> for UnsubscribeNoticeError {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Recv
    }
}

/// Wait handle returned by tracked unsubscribe APIs.
#[derive(Debug)]
pub struct UnsubscribeNotice(NoticeRx<UnsubAck, UnsubscribeNoticeError>);

impl UnsubscribeNotice {
    /// Wait for `UnsubAck` by blocking the current thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// unsubscribe fails before an `UnsubAck` is available.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait(self) -> UnsubscribeNoticeResult {
        self.0.wait_blocking()
    }

    /// Wait for `UnsubAck` asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// unsubscribe fails before an `UnsubAck` is available.
    pub async fn wait_async(self) -> UnsubscribeNoticeResult {
        self.0.wait_async().await
    }

    /// Wait for unsubscribe completion and treat failing `UnsubAck` reasons as
    /// completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe fails before `UnsubAck`, or if
    /// `UnsubAck` contains failing reasons.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait_completion(self) -> Result<(), UnsubscribeNoticeError> {
        validate_v5_unsuback_completion(&self.wait()?)
    }

    /// Wait asynchronously for unsubscribe completion and treat failing
    /// `UnsubAck` reasons as completion errors.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe fails before `UnsubAck`, or if
    /// `UnsubAck` contains failing reasons.
    pub async fn wait_completion_async(self) -> Result<(), UnsubscribeNoticeError> {
        validate_v5_unsuback_completion(&self.wait_async().await?)
    }
}

#[non_exhaustive]
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthNoticeError {
    #[error("broker rejected authentication with CONNACK reason {0:?}")]
    BrokerRejected(crate::ConnectReturnCode),
    #[error("broker disconnected during authentication with reason {0:?}")]
    BrokerDisconnected(crate::DisconnectReasonCode),
    #[cfg(feature = "ordered-shutdown")]
    #[error("request discarded after ordered disconnect")]
    DiscardedAfterDisconnectBarrier,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request superseded by immediate disconnect")]
    ShutdownSupersededByImmediate,

    #[cfg(feature = "ordered-shutdown")]
    #[error("request interrupted by shutdown; delivery may be ambiguous")]
    ShutdownInterrupted,

    #[error("event loop dropped notice sender")]
    Recv,
    #[error("authentication exchange was dropped due to session reset")]
    SessionReset,
    #[error("authentication exchange was dropped at an isolated broker redirect boundary")]
    Redirected,
    #[error("authentication exchange failed due to a protocol error")]
    ProtocolError,
    #[error("authentication failed: {0}")]
    AuthenticationFailed(String),
    #[error("connection closed before authentication completed")]
    ConnectionClosed,
    #[error("re-authentication is already active")]
    OverlappingReauth,
    #[error("re-authentication requires a CONNECT Authentication Method")]
    MissingAuthenticationMethod,
}

impl From<oneshot::error::RecvError> for AuthNoticeError {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Recv
    }
}

impl AuthFailureReason {
    pub(crate) fn from_notice_error(error: AuthNoticeError) -> Self {
        #[cfg(not(feature = "ordered-shutdown"))]
        match error {
            AuthNoticeError::BrokerRejected(_) | AuthNoticeError::ConnectionClosed => {
                Self::ConnectionClosed
            }
            AuthNoticeError::BrokerDisconnected(reason) => Self::BrokerDisconnected(reason),
            AuthNoticeError::Recv => Self::NoticeDropped,
            AuthNoticeError::SessionReset => Self::SessionReset,
            AuthNoticeError::Redirected => Self::Redirected,
            AuthNoticeError::ProtocolError => Self::ProtocolError,
            AuthNoticeError::AuthenticationFailed(message) => Self::AuthenticationFailed(message),
            AuthNoticeError::OverlappingReauth => Self::OverlappingReauth,
            AuthNoticeError::MissingAuthenticationMethod => Self::MissingAuthenticationMethod,
        }

        #[cfg(feature = "ordered-shutdown")]
        match error {
            AuthNoticeError::BrokerDisconnected(reason) => Self::BrokerDisconnected(reason),
            AuthNoticeError::BrokerRejected(_)
            | AuthNoticeError::DiscardedAfterDisconnectBarrier
            | AuthNoticeError::ShutdownInterrupted
            | AuthNoticeError::ShutdownSupersededByImmediate
            | AuthNoticeError::ConnectionClosed => Self::ConnectionClosed,
            AuthNoticeError::Recv => Self::NoticeDropped,
            AuthNoticeError::SessionReset => Self::SessionReset,
            AuthNoticeError::Redirected => Self::Redirected,
            AuthNoticeError::ProtocolError => Self::ProtocolError,
            AuthNoticeError::AuthenticationFailed(message) => Self::AuthenticationFailed(message),
            AuthNoticeError::OverlappingReauth => Self::OverlappingReauth,
            AuthNoticeError::MissingAuthenticationMethod => Self::MissingAuthenticationMethod,
        }
    }
}

/// Wait handle returned by tracked re-authentication APIs.
#[derive(Debug)]
pub struct AuthNotice(NoticeRx<AuthOutcome, AuthNoticeError>);

impl AuthNotice {
    /// Wait for the authentication result by blocking the current thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// authentication exchange fails before a result is available.
    ///
    /// # Panics
    ///
    /// Panics if called in an async context.
    pub fn wait(self) -> AuthNoticeResult {
        self.0.wait_blocking()
    }

    /// Wait for the authentication result asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the event loop drops the notice sender or if the
    /// authentication exchange fails before a result is available.
    pub async fn wait_async(self) -> AuthNoticeResult {
        self.0.wait_async().await
    }
}

#[cfg(feature = "bounded-publish")]
#[derive(Debug)]
pub struct PublishNoticeTx {
    sender: Option<oneshot::Sender<PublishNoticeOutcome>>,
    reservation: Option<crate::publish_budget::PublishReservation>,
    possibly_transmitted: bool,
    #[cfg(feature = "ordered-shutdown")]
    observation: Option<crate::disconnect::Observation>,
}

#[cfg(feature = "bounded-publish")]
impl PublishNoticeTx {
    pub(crate) const fn internal() -> Self {
        Self {
            sender: None,
            reservation: None,
            possibly_transmitted: false,
            #[cfg(feature = "ordered-shutdown")]
            observation: None,
        }
    }

    pub(crate) fn new() -> (Self, PublishNotice) {
        let (sender, receiver) = oneshot::channel();
        (
            Self {
                sender: Some(sender),
                ..Self::internal()
            },
            PublishNotice(receiver),
        )
    }

    pub(crate) fn reserve(
        &mut self,
        reservation: Option<crate::publish_budget::PublishReservation>,
    ) {
        debug_assert!(self.reservation.is_none());
        self.reservation = reservation;
    }

    pub(crate) const fn mark_transmission_started(&mut self) {
        self.possibly_transmitted = true;
    }

    pub(crate) fn rollback_admission(&mut self) {
        if let Some(reservation) = self.reservation.take() {
            reservation.rollback();
        }
    }

    pub(crate) fn success(self, result: PublishResult) {
        self.finish(Ok(result));
    }
    pub(crate) fn error(self, error: PublishNoticeError) {
        self.finish(Err(error));
    }

    fn finish(mut self, result: Result<PublishResult, PublishNoticeError>) {
        #[cfg(feature = "ordered-shutdown")]
        if let Some(observation) = self.observation.take() {
            observation.finish(match &result {
                Ok(result) => validate_v5_publish_completion(result),
                Err(error) => Err(error.clone()),
            });
        }
        // Release before waking observers. Destruction of an unprocessed sender also releases.
        drop(self.reservation.take());
        if let Some(sender) = self.sender.take() {
            _ = sender.send(PublishNoticeOutcome {
                result,
                possibly_transmitted: self.possibly_transmitted,
            });
        }
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) fn observe(&mut self, ledger: &std::sync::Arc<crate::disconnect::Ledger>) {
        if self.observation.is_none() {
            self.observation = Some(crate::disconnect::Observation::new(ledger.clone()));
        }
    }
}

#[cfg(all(not(feature = "bounded-publish"), not(feature = "ordered-shutdown")))]
#[derive(Debug)]
pub struct PublishNoticeTx(NoticeTx<PublishResult, PublishNoticeError>);

#[cfg(all(not(feature = "bounded-publish"), feature = "ordered-shutdown"))]
#[derive(Debug)]
pub struct PublishNoticeTx(
    NoticeTx<PublishResult, PublishNoticeError>,
    Option<crate::disconnect::Observation>,
);

#[cfg(not(feature = "bounded-publish"))]
impl PublishNoticeTx {
    #[cfg(feature = "ordered-shutdown")]
    pub(crate) const fn internal() -> Self {
        Self(NoticeTx(None), None)
    }

    pub(crate) fn new() -> (Self, PublishNotice) {
        let (tx, rx) = notice_channel();
        #[cfg(not(feature = "ordered-shutdown"))]
        {
            (Self(tx), PublishNotice(rx.0))
        }
        #[cfg(feature = "ordered-shutdown")]
        {
            (Self(tx, None), PublishNotice(rx.0))
        }
    }

    pub(crate) fn success(self, result: PublishResult) {
        #[cfg(feature = "ordered-shutdown")]
        if let Some(observation) = self.1 {
            observation.finish(validate_v5_publish_completion(&result));
        }

        self.0.success(result);
    }

    pub(crate) fn error(self, err: PublishNoticeError) {
        #[cfg(feature = "ordered-shutdown")]
        if let Some(observation) = self.1 {
            observation.finish(Err(err.clone()));
        }

        self.0.error(err);
    }

    #[cfg(feature = "ordered-shutdown")]
    pub(crate) fn observe(&mut self, ledger: &std::sync::Arc<crate::disconnect::Ledger>) {
        if self.1.is_none() {
            self.1 = Some(crate::disconnect::Observation::new(ledger.clone()));
        }
    }
}

#[cfg(feature = "ordered-shutdown")]
impl PublishNoticeTx {
    // The application notice ends at the redirect boundary. Ordered shutdown
    // follows the exchange instead and will observe its restored envelope.
    pub(crate) fn park_for_redirect(mut self) {
        #[cfg(feature = "bounded-publish")]
        let observation = self.observation.take();
        #[cfg(not(feature = "bounded-publish"))]
        let observation = self.1.take();
        if let Some(observation) = observation {
            observation.park();
        }
        self.error(PublishNoticeError::Redirected);
    }
}

#[derive(Debug)]
pub struct SubscribeNoticeTx(NoticeTx<SubAck, SubscribeNoticeError>);

impl SubscribeNoticeTx {
    pub(crate) fn new() -> (Self, SubscribeNotice) {
        let (tx, rx) = notice_channel();
        (Self(tx), SubscribeNotice(rx))
    }

    pub(crate) fn success(self, suback: SubAck) {
        self.0.success(suback);
    }

    pub(crate) fn error(self, err: SubscribeNoticeError) {
        self.0.error(err);
    }
}

#[derive(Debug)]
pub struct UnsubscribeNoticeTx(NoticeTx<UnsubAck, UnsubscribeNoticeError>);

impl UnsubscribeNoticeTx {
    pub(crate) fn new() -> (Self, UnsubscribeNotice) {
        let (tx, rx) = notice_channel();
        (Self(tx), UnsubscribeNotice(rx))
    }

    pub(crate) fn success(self, unsuback: UnsubAck) {
        self.0.success(unsuback);
    }

    pub(crate) fn error(self, err: UnsubscribeNoticeError) {
        self.0.error(err);
    }
}

#[derive(Debug)]
pub enum DeferredNotice {
    Publish(PublishNoticeTx, PublishResult),
    Subscribe(SubscribeNoticeTx, SubAck),
    Unsubscribe(UnsubscribeNoticeTx, UnsubAck),
}

impl DeferredNotice {
    pub(crate) fn complete(self) {
        match self {
            Self::Publish(notice, result) => notice.success(result),
            Self::Subscribe(notice, suback) => notice.success(suback),
            Self::Unsubscribe(notice, unsuback) => notice.success(unsuback),
        }
    }

    pub(crate) fn persistence_error(self, error: String) {
        match self {
            Self::Publish(notice, _) => notice.error(PublishNoticeError::SessionPersistence(error)),
            Self::Subscribe(notice, _) => {
                notice.error(SubscribeNoticeError::SessionPersistence(error));
            }
            Self::Unsubscribe(notice, _) => {
                notice.error(UnsubscribeNoticeError::SessionPersistence(error));
            }
        }
    }
}

#[derive(Debug)]
pub struct AuthNoticeTx(NoticeTx<AuthOutcome, AuthNoticeError>);

impl AuthNoticeTx {
    pub(crate) fn new() -> (Self, AuthNotice) {
        let (tx, rx) = notice_channel();
        (Self(tx), AuthNotice(rx))
    }

    pub(crate) fn success(self, outcome: AuthOutcome) {
        self.0.success(outcome);
    }

    pub(crate) fn error(self, err: AuthNoticeError) {
        self.0.error(err);
    }
}

#[derive(Debug)]
pub enum TrackedNoticeTx {
    // ACK requests use the envelope's notice slot for their submission guard.
    AckSubmission(Box<rumqttc_core::ack_submissions::AckSubmission>),
    Publish(PublishNoticeTx),
    Subscribe(SubscribeNoticeTx),
    Unsubscribe(UnsubscribeNoticeTx),
    Auth(AuthNoticeTx),
}

fn validate_v5_publish_completion(result: &PublishResult) -> Result<(), PublishNoticeError> {
    match result {
        PublishResult::Qos0Flushed => Ok(()),
        PublishResult::Qos1(puback)
            if puback.reason == PubAckReason::Success
                || puback.reason == PubAckReason::NoMatchingSubscribers =>
        {
            Ok(())
        }
        PublishResult::Qos1(puback) => Err(PublishNoticeError::V5PubAck(puback.reason)),
        PublishResult::Qos2Completed(pubcomp) if pubcomp.reason == PubCompReason::Success => Ok(()),
        PublishResult::Qos2Recovered(pubcomp)
            if pubcomp.reason == PubCompReason::PacketIdentifierNotFound =>
        {
            Ok(())
        }
        PublishResult::Qos2Completed(pubcomp) | PublishResult::Qos2Recovered(pubcomp) => {
            Err(PublishNoticeError::V5PubComp(pubcomp.reason))
        }
        PublishResult::Qos2PubRecRejected(pubrec) => {
            Err(PublishNoticeError::V5PubRec(pubrec.reason))
        }
    }
}

fn validate_v5_suback_completion(suback: &SubAck) -> Result<(), SubscribeNoticeError> {
    let failures: Vec<_> = suback
        .return_codes
        .iter()
        .filter(|reason| !matches!(reason, V5SubscribeReasonCode::Success(_)))
        .copied()
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(SubscribeNoticeError::V5SubAckFailure(failures))
    }
}

fn validate_v5_unsuback_completion(unsuback: &UnsubAck) -> Result<(), UnsubscribeNoticeError> {
    let failures: Vec<_> = unsuback
        .reasons
        .iter()
        .filter(|reason| {
            **reason != V5UnsubAckReason::Success
                && **reason != V5UnsubAckReason::NoSubscriptionExisted
        })
        .copied()
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(UnsubscribeNoticeError::V5UnsubAckFailure(failures))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "bounded-publish")]
    use crate::publish_admission::PublishProgress;
    #[cfg(feature = "bounded-publish")]
    use crate::publish_budget::{PublishBudget, PublishBudgetLimits};

    #[cfg(feature = "bounded-publish")]
    fn one_publish_budget() -> std::sync::Arc<PublishBudget> {
        PublishBudget::new(
            PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 5,
            },
            std::sync::Arc::new(PublishProgress::default()),
            false,
        )
    }

    #[test]
    #[cfg(feature = "bounded-publish")]
    fn terminal_publish_results_release_capacity_before_observation() {
        let mut recovered = PubComp::new(1, None);
        recovered.reason = PubCompReason::PacketIdentifierNotFound;
        let mut rejected = PubRec::new(1, None);
        rejected.reason = PubRecReason::NotAuthorized;
        for result in [
            PublishResult::Qos0Flushed,
            PublishResult::Qos1(PubAck::new(1, None)),
            PublishResult::Qos2Completed(PubComp::new(1, None)),
            PublishResult::Qos2Recovered(recovered),
            PublishResult::Qos2PubRecRejected(rejected),
        ] {
            let budget = one_publish_budget();
            let (mut sender, notice) = PublishNoticeTx::new();
            sender.reserve(Some(budget.reserve(5).unwrap()));
            sender.success(result.clone());
            let next = budget
                .reserve(5)
                .expect("terminal work releases before observation");
            assert_eq!(notice.wait(), Ok(result));
            assert_eq!(budget.snapshot().outstanding, 1);
            assert_eq!(budget.snapshot().retained_bytes, 5);
            drop(next);
            assert_eq!(budget.snapshot().outstanding, 0);
            assert_eq!(budget.snapshot().retained_bytes, 0);
        }
    }

    #[test]
    #[cfg(feature = "bounded-publish")]
    fn terminal_publish_errors_release_capacity_with_dropped_observers() {
        let errors = vec![
            PublishNoticeError::Recv,
            PublishNoticeError::SessionReset,
            PublishNoticeError::Redirected,
            PublishNoticeError::BrokerOnlySessionResume,
            PublishNoticeError::RetainNotSupported,
            PublishNoticeError::QoSNotSupported {
                requested: QoS::ExactlyOnce,
                maximum: QoS::AtMostOnce,
            },
            PublishNoticeError::TopicAliasReplayUnavailable(1),
            PublishNoticeError::TopicAliasInvalid {
                alias: 2,
                maximum: 1,
            },
            PublishNoticeError::TopicAliasMappingUnavailable(1),
            PublishNoticeError::Qos0NotFlushed,
            PublishNoticeError::SessionPersistence("store unavailable".into()),
            PublishNoticeError::V5PubAck(PubAckReason::NotAuthorized),
            PublishNoticeError::V5PubRec(PubRecReason::NotAuthorized),
            PublishNoticeError::V5PubComp(PubCompReason::PacketIdentifierNotFound),
        ];
        #[cfg(feature = "ordered-shutdown")]
        let errors = errors.into_iter().chain([
            PublishNoticeError::DiscardedAfterDisconnectBarrier,
            PublishNoticeError::ShutdownSupersededByImmediate,
            PublishNoticeError::ShutdownInterrupted,
        ]);
        for error in errors {
            for observe in [false, true] {
                let budget = one_publish_budget();
                let (mut sender, notice) = PublishNoticeTx::new();
                sender.reserve(Some(budget.reserve(5).unwrap()));
                let notice = observe.then_some(notice);
                assert_eq!(budget.snapshot().outstanding, 1);
                assert!(budget.reserve(5).is_err());
                sender.error(error.clone());
                let next = budget
                    .reserve(5)
                    .expect("error releases without an observer");
                if let Some(notice) = notice {
                    assert_eq!(notice.wait(), Err(error.clone()));
                }
                assert_eq!(budget.snapshot().outstanding, 1);
                assert_eq!(budget.snapshot().retained_bytes, 5);
                drop(next);
                assert_eq!(budget.snapshot().outstanding, 0);
                assert_eq!(budget.snapshot().retained_bytes, 0);
            }
        }
    }

    #[test]
    #[cfg(feature = "bounded-publish")]
    fn abandoning_native_publish_releases_capacity_without_observer_ownership() {
        for observe in [false, true] {
            let budget = one_publish_budget();
            let (mut sender, notice) = PublishNoticeTx::new();
            sender.reserve(Some(budget.reserve(5).unwrap()));
            let notice = observe.then_some(notice);
            assert_eq!(budget.snapshot().outstanding, 1);
            drop(sender);
            let next = budget
                .reserve(5)
                .expect("abandoned native work releases capacity");
            if let Some(notice) = notice {
                assert_eq!(notice.wait(), Err(PublishNoticeError::Recv));
            }
            assert_eq!(budget.snapshot().outstanding, 1);
            drop(next);
            assert_eq!(budget.snapshot().outstanding, 0);
            assert_eq!(budget.snapshot().retained_bytes, 0);
        }
    }

    #[test]
    fn blocking_publish_wait_returns_result() {
        let (tx, notice) = PublishNoticeTx::new();
        tx.success(PublishResult::Qos0Flushed);
        assert_eq!(notice.wait(), Ok(PublishResult::Qos0Flushed));
    }

    #[tokio::test]
    async fn async_publish_wait_returns_error() {
        let (tx, notice) = PublishNoticeTx::new();
        tx.error(PublishNoticeError::SessionReset);
        let err = notice.wait_async().await.unwrap_err();
        assert_eq!(err, PublishNoticeError::SessionReset);
    }

    #[test]
    fn publish_completion_fails_on_rejected_puback() {
        let (tx, notice) = PublishNoticeTx::new();
        let mut puback = PubAck::new(1, None);
        puback.reason = PubAckReason::ImplementationSpecificError;
        tx.success(PublishResult::Qos1(puback));
        assert_eq!(
            notice.wait_completion(),
            Err(PublishNoticeError::V5PubAck(
                PubAckReason::ImplementationSpecificError
            ))
        );
    }

    #[test]
    fn publish_completion_accepts_packet_identifier_not_found_during_recovery() {
        let (tx, notice) = PublishNoticeTx::new();
        let mut pubcomp = PubComp::new(1, None);
        pubcomp.reason = PubCompReason::PacketIdentifierNotFound;
        tx.success(PublishResult::Qos2Recovered(pubcomp));

        assert_eq!(notice.wait_completion(), Ok(()));
    }

    #[test]
    fn publish_completion_rejects_packet_identifier_not_found_outside_recovery() {
        let (tx, notice) = PublishNoticeTx::new();
        let mut pubcomp = PubComp::new(1, None);
        pubcomp.reason = PubCompReason::PacketIdentifierNotFound;
        tx.success(PublishResult::Qos2Completed(pubcomp));

        assert_eq!(
            notice.wait_completion(),
            Err(PublishNoticeError::V5PubComp(
                PubCompReason::PacketIdentifierNotFound
            ))
        );
    }

    #[test]
    fn blocking_subscribe_wait_returns_suback() {
        let (tx, notice) = SubscribeNoticeTx::new();
        let suback = SubAck {
            pkid: 1,
            return_codes: vec![V5SubscribeReasonCode::Success(QoS::AtLeastOnce)],
            properties: None,
        };
        tx.success(suback.clone());
        assert_eq!(notice.wait(), Ok(suback));
    }

    #[test]
    fn subscribe_completion_fails_on_failure_return_code() {
        let (tx, notice) = SubscribeNoticeTx::new();
        tx.success(SubAck {
            pkid: 1,
            return_codes: vec![V5SubscribeReasonCode::Unspecified],
            properties: None,
        });
        assert_eq!(
            notice.wait_completion(),
            Err(SubscribeNoticeError::V5SubAckFailure(vec![
                V5SubscribeReasonCode::Unspecified
            ]))
        );
    }

    #[tokio::test]
    async fn async_unsubscribe_wait_returns_error() {
        let (tx, notice) = UnsubscribeNoticeTx::new();
        tx.error(UnsubscribeNoticeError::SessionReset);
        let err = notice.wait_async().await.unwrap_err();
        assert_eq!(err, UnsubscribeNoticeError::SessionReset);
    }
}
