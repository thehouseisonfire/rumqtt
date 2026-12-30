#![cfg(feature = "async-redirect")]

use rumqttc::{
    AsyncClient, ConnectionError, ConnectionObservation, ConnectionRoute, Event, EventLoop,
    MqttOptions, OwnedRedirectContext, PersistedSession, RedirectClientId, RedirectDecision,
    RedirectFailure, RedirectPolicy, RedirectPolicyFailure, RedirectSession, RedirectSource,
    RedirectTargetError, RedirectTargetProfile, SessionStore, SessionStoreError, SessionStoreKey,
    Transport,
};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const BUDGET: Duration = Duration::from_secs(30);
const WAIT: Duration = Duration::from_secs(3);
type Decision = (OwnedRedirectContext, oneshot::Sender<RedirectDecision>);

fn setup(
    disconnect: bool,
    budget: Duration,
) -> (AsyncClient, EventLoop, mpsc::UnboundedReceiver<Decision>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let policy = RedirectPolicy::new_async(NonZeroUsize::new(2).unwrap(), budget, move |request| {
        let (reply, answer) = oneshot::channel();
        tx.send((request, reply)).unwrap();
        async move { Ok(answer.await.unwrap()) }
    })
    .unwrap();
    let (client, driver) = setup_with_policy(disconnect, policy);
    (client, driver, rx)
}

fn setup_with_policy(disconnect: bool, policy: RedirectPolicy) -> (AsyncClient, EventLoop) {
    let mut options = MqttOptions::new("origin", "origin.example");
    options
        .set_redirect_policy(policy)
        .set_socket_connector(move |address, _| {
            assert!(matches!(
                address.as_str(),
                "origin.example:1883" | "first.example:1883"
            ));
            let (client, mut peer) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let mut header = [0; 2];
                peer.read_exact(&mut header).await.unwrap();
                assert_eq!(header[0], 0x10);
                peer.read_exact(&mut vec![0; usize::from(header[1])])
                    .await
                    .unwrap();
                let mut packet = if disconnect {
                    vec![0x20, 3, 0, 0, 0, 0xe0, 0, 0x9c]
                } else {
                    vec![0x20, 0, 0, 0x9c]
                };
                let reference = b"first.example second.example";
                let len = u8::try_from(reference.len()).unwrap();
                if disconnect {
                    packet[6] = len + 5;
                } else {
                    packet[1] = len + 6;
                }
                packet.extend([len + 3, 0x1c, 0, len]);
                packet.extend(reference);
                peer.write_all(&packet).await.unwrap();
            });
            async move { Ok(client) }
        });
    AsyncClient::builder(options).capacity(4).build()
}

fn assert_failure(error: ConnectionError, expected: RedirectPolicyFailure) {
    let ConnectionError::Redirect(error) = error else {
        panic!("{error:?}")
    };
    assert!(
        matches!(error.failure, RedirectFailure::Target(RedirectTargetError::Policy(f)) if f == expected)
    );
}

#[tokio::test]
async fn deferred_decisions_select_only_advertised_targets_for_both_packet_sources() {
    for disconnect in [false, true] {
        let (_client, mut driver, mut rx) = setup(disconnect, BUDGET);
        if disconnect {
            assert!(matches!(driver.poll().await.unwrap(), Event::Incoming(_)));
        }
        let (event, ()) = timeout(WAIT, async {
            tokio::join!(driver.poll(), async {
                let (request, reply) = rx.recv().await.unwrap();
                assert_eq!(request.attempt, 1);
                assert_eq!(request.client_id, "origin");
                assert_eq!(
                    request.outcome.source,
                    if disconnect {
                        RedirectSource::Disconnect
                    } else {
                        RedirectSource::ConnAck
                    }
                );
                assert_eq!(request.references[1].host(), "second.example");
                let target = RedirectTargetProfile::isolated(
                    request.references[1].clone(),
                    Transport::tcp(),
                )
                .unwrap();
                reply.send(RedirectDecision::follow(target)).unwrap();
            })
        })
        .await
        .unwrap();
        assert!(matches!(event.unwrap(), Event::Redirect(_)));
        assert_eq!(
            driver.options.broker().tcp_address().unwrap().0,
            "second.example"
        );
    }
}

#[tokio::test]
async fn asynchronous_approval_cannot_substitute_an_unadvertised_target() {
    let (_client, mut driver, mut rx) = setup(false, BUDGET);
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.poll(), async {
            let (_, reply) = rx.recv().await.unwrap();
            let mut references = rumqttc::parse_server_references(Some("other.example")).unwrap();
            let target =
                RedirectTargetProfile::isolated(references.remove(0), Transport::tcp()).unwrap();
            reply.send(RedirectDecision::follow(target)).unwrap();
        })
    })
    .await
    .unwrap();
    let Err(ConnectionError::Redirect(error)) = result else {
        panic!("{result:?}")
    };
    assert!(matches!(error.failure, RedirectFailure::UnadvertisedTarget));
    assert_eq!(driver.options.client_id(), "origin");
}

#[tokio::test]
async fn an_earlier_target_deadline_cannot_be_extended_by_async_approval() {
    let (_client, mut driver, mut rx) = setup(false, BUDGET);
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.poll(), async {
            let (request, reply) = rx.recv().await.unwrap();
            let target =
                RedirectTargetProfile::isolated(request.references[0].clone(), Transport::tcp())
                    .unwrap()
                    .decision_deadline(std::time::Instant::now());
            reply.send(RedirectDecision::follow(target)).unwrap();
        })
    })
    .await
    .unwrap();
    assert_failure(result.unwrap_err(), RedirectPolicyFailure::Timeout);
    assert_eq!(driver.options.client_id(), "origin");
}

#[tokio::test]
async fn cancelling_poll_discards_the_answer_and_preserves_the_origin() {
    let (_client, mut driver, mut rx) = setup(false, BUDGET);
    let (_, reply) = tokio::select! {
        result = driver.poll() => panic!("{result:?}"),
        request = timeout(WAIT, rx.recv()) => request.unwrap().unwrap(),
    };
    assert!(reply.send(RedirectDecision::Reject).is_err());
    assert_failure(
        driver.poll().await.unwrap_err(),
        RedirectPolicyFailure::Callback,
    );
    assert_eq!(driver.options.client_id(), "origin");
    assert_eq!(
        driver.options.broker().tcp_address().unwrap().0,
        "origin.example"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn expired_decision_closes_reply_channel_before_returning_timeout() {
    tokio::time::advance(BUDGET * 2).await;
    let (_client, mut driver, mut rx) = setup(false, BUDGET);
    let started = tokio::time::Instant::now();
    assert_failure(
        driver.poll().await.unwrap_err(),
        RedirectPolicyFailure::Timeout,
    );
    assert!(started.elapsed() >= BUDGET.checked_sub(Duration::from_secs(1)).unwrap());
    let (_, reply) = rx.try_recv().unwrap();
    assert!(reply.is_closed());
    assert_eq!(driver.options.client_id(), "origin");
}

#[tokio::test]
async fn admitted_shutdown_interrupts_deferred_work() {
    for immediate in [true, false] {
        let (client, mut driver, mut rx) = setup(true, BUDGET);
        driver.poll().await.unwrap();
        let (result, reply) = timeout(WAIT, async {
            tokio::join!(driver.poll(), async {
                let (_, reply) = rx.recv().await.unwrap();
                if immediate {
                    client.try_disconnect_now().unwrap();
                } else {
                    client.try_disconnect().unwrap();
                }
                reply
            })
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(ConnectionError::RequestsDone)));
        assert!(reply.is_closed());
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn ordered_shutdown_interrupts_deferred_work_without_a_deadline() {
    let (client, mut driver, mut rx) = setup(false, BUDGET);
    let (result, reply) = timeout(WAIT, async {
        tokio::join!(driver.poll(), async {
            let (_, reply) = rx.recv().await.unwrap();
            let _notice = client.try_disconnect_after_queued().unwrap();
            reply
        })
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(ConnectionError::OrderedDisconnect(
            rumqttc::DisconnectNoticeError::Redirected
        ))
    ));
    assert!(reply.is_closed());
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn immediate_shutdown_supersedes_an_ordered_fence_during_approval() {
    use rumqttc::{
        DisconnectNoticeError, PublishNoticeError, PublishOptions, QoS, SubscribeNoticeError,
    };

    for disconnect in [false, true] {
        let (client, mut driver, mut rx) = setup(disconnect, BUDGET);
        if disconnect {
            driver.poll().await.unwrap();
        }
        timeout(WAIT, async {
            let (result, (reply, ordered, publish, subscribe)) =
                tokio::join!(driver.poll(), async {
                    let (_, reply) = rx.recv().await.unwrap();
                    let publish = client
                        .try_publish_tracked(
                            "redirect/publish",
                            "pending",
                            PublishOptions::new(QoS::AtLeastOnce),
                        )
                        .unwrap();
                    let subscribe = client
                        .try_subscribe_tracked("redirect/controls", QoS::AtMostOnce)
                        .unwrap();
                    let ordered = client.try_disconnect_after_queued().unwrap();
                    client.try_disconnect_now().unwrap();
                    (reply, ordered, publish, subscribe)
                });
            assert!(matches!(result, Err(ConnectionError::RequestsDone)));
            assert!(reply.is_closed());
            assert!(matches!(
                ordered.wait_async().await,
                Err(DisconnectNoticeError::SupersededByImmediate)
            ));
            assert!(matches!(
                publish.wait_async().await,
                Err(PublishNoticeError::ShutdownSupersededByImmediate)
            ));
            assert!(matches!(
                subscribe.wait_async().await,
                Err(SubscribeNoticeError::ShutdownSupersededByImmediate)
            ));
        })
        .await
        .unwrap();
        assert_eq!(driver.options.client_id(), "origin");
    }
}

// A weak reference distinguishes releasing the temporary store during rollback
// from merely dropping it later when the application destroys the driver.
#[derive(Debug)]
struct TargetStore;

type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SessionStoreError>> + Send + 'a>>;

impl SessionStore for TargetStore {
    fn load<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, Option<PersistedSession>> {
        Box::pin(async { Ok(None) })
    }

    fn save<'a>(&'a self, _: &'a SessionStoreKey, _: &'a PersistedSession) -> StoreFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn clear<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

async fn approve_temporary_target(
    driver: &mut EventLoop,
    rx: &mut mpsc::UnboundedReceiver<Decision>,
) -> Weak<TargetStore> {
    let store = Arc::new(TargetStore);
    let lease = Arc::downgrade(&store);
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.poll(), async {
            let (request, reply) = rx.recv().await.unwrap();
            let profile =
                RedirectTargetProfile::isolated(request.references[0].clone(), Transport::tcp())
                    .unwrap()
                    .client_id(RedirectClientId::Replace("target".into()))
                    .session(RedirectSession::Reuse {
                        store_scope: "target-scope".into(),
                    })
                    .session_store_arc(store);
            reply.send(RedirectDecision::follow(profile)).unwrap();
        })
    })
    .await
    .unwrap();
    assert!(matches!(result, Ok(Event::Redirect(_))));
    assert_eq!(driver.options.client_id(), "target");
    assert!(driver.diagnostics().redirect.active);
    assert!(lease.upgrade().is_some());
    lease
}

#[tokio::test]
async fn shutdown_during_nested_approval_rolls_back_the_unestablished_target() {
    for immediate in [false, true] {
        let (client, mut driver, mut rx) = setup(false, BUDGET);
        let observation = ConnectionObservation::default();
        driver.set_connection_observation(observation.clone());
        let lease = approve_temporary_target(&mut driver, &mut rx).await;
        assert_eq!(
            observation.snapshot().route,
            ConnectionRoute::TemporaryTarget
        );
        let (result, reply) = timeout(WAIT, async {
            tokio::join!(driver.poll(), async {
                let (request, reply) = rx.recv().await.unwrap();
                assert_eq!(request.attempt, 2);
                if immediate {
                    client.try_disconnect_now().unwrap();
                } else {
                    client.try_disconnect().unwrap();
                }
                reply
            })
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(ConnectionError::RequestsDone)));
        assert!(reply.is_closed());
        assert_eq!(
            driver.options.broker().tcp_address().unwrap().0,
            "origin.example"
        );
        assert_eq!(driver.options.client_id(), "origin");
        assert_eq!(observation.snapshot().route, ConnectionRoute::Origin);
        assert!(!driver.diagnostics().redirect.active);
        assert!(lease.upgrade().is_none());
        assert!(matches!(
            driver.poll().await,
            Err(ConnectionError::RequestsDone)
        ));
    }
}

#[cfg(feature = "session-recovery")]
#[tokio::test]
async fn recovery_during_approval_restores_the_route_and_keeps_the_pinned_identity() {
    for (route, identity) in [
        (ConnectionRoute::Origin, "origin"),
        (ConnectionRoute::TemporaryTarget, "target"),
    ] {
        let (_client, mut driver, mut rx) = setup(false, BUDGET);
        let observation = ConnectionObservation::default();
        driver.set_connection_observation(observation.clone());
        if route == ConnectionRoute::TemporaryTarget {
            approve_temporary_target(&mut driver, &mut rx).await;
        }
        let gate = driver.session_recovery_gate();
        let (result, reply) = timeout(WAIT, async {
            tokio::join!(driver.poll(), async {
                let (_, reply) = rx.recv().await.unwrap();
                assert_eq!(
                    observation.snapshot().route,
                    ConnectionRoute::RedirectTransition
                );
                gate.request().unwrap();
                reply
            })
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(ConnectionError::SessionRecoveryPending)
        ));
        assert!(reply.is_closed());
        assert_eq!(observation.snapshot().route, route);
        driver.abandon_session_for_recovery().await.unwrap();
        assert_eq!(observation.snapshot().route, route);
        assert_eq!(driver.options.client_id(), identity);
        assert!(gate.identity_matches(identity, driver.options.session_store_scope()));
    }
}

#[test]
fn asynchronous_policy_requires_a_finite_budget() {
    for timeout in [Duration::ZERO, Duration::MAX] {
        assert_eq!(
            RedirectPolicy::new_async(NonZeroUsize::MIN, timeout, |_| async {
                Ok(RedirectDecision::Reject)
            })
            .unwrap_err(),
            RedirectPolicyFailure::InvalidResponse
        );
    }
}

#[cfg(any(feature = "ordered-shutdown", feature = "session-recovery"))]
async fn cancel_after_admission<T>(
    driver: &mut EventLoop,
    rx: &mut mpsc::UnboundedReceiver<Decision>,
    admit: impl FnOnce() -> T,
) -> T {
    let mut poll = Box::pin(driver.poll());
    let (_, reply) = tokio::select! {
        result = &mut poll => panic!("unexpected poll result {result:?}"),
        request = timeout(WAIT, rx.recv()) => request.unwrap().unwrap(),
    };
    // Drop the poll before it can observe the admission notification.
    let admitted = admit();
    drop(poll);
    assert!(reply.is_closed());
    admitted
}

#[cfg(feature = "session-recovery")]
async fn recover_cancelled_approval(repoll: bool) {
    for (route, identity) in [
        (ConnectionRoute::TemporaryTarget, "target"),
        (ConnectionRoute::Origin, "origin"),
    ] {
        let (_client, mut driver, mut rx) = setup(false, BUDGET);
        let observation = ConnectionObservation::default();
        driver.set_connection_observation(observation.clone());
        let lease = if route == ConnectionRoute::TemporaryTarget {
            Some(approve_temporary_target(&mut driver, &mut rx).await)
        } else {
            None
        };
        let gate = driver.session_recovery_gate();
        cancel_after_admission(&mut driver, &mut rx, || {
            assert_eq!(
                observation.snapshot().route,
                ConnectionRoute::RedirectTransition
            );
            gate.request().unwrap();
        })
        .await;
        if repoll {
            assert!(matches!(
                timeout(WAIT, driver.poll()).await.unwrap(),
                Err(ConnectionError::SessionRecoveryPending)
            ));
            assert_eq!(observation.snapshot().route, route);
        }
        timeout(WAIT, driver.abandon_session_for_recovery())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observation.snapshot().route, route);
        assert_eq!(driver.options.client_id(), identity);
        assert!(gate.identity_matches(identity, driver.options.session_store_scope()));
        if let Some(lease) = lease {
            assert!(lease.upgrade().is_some());
            assert!(gate.identity_matches("target", "target-scope"));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(feature = "session-recovery")]
#[tokio::test]
async fn recovery_keeps_the_pinned_route_when_the_approval_poll_is_cancelled() {
    recover_cancelled_approval(true).await;
}

#[cfg(feature = "session-recovery")]
#[tokio::test]
async fn recovery_can_abandon_directly_after_cancelling_the_approval_poll() {
    recover_cancelled_approval(false).await;
}

#[cfg(feature = "ordered-shutdown")]
mod cancelled_ordered {
    use super::*;
    use rumqttc::{DisconnectNoticeError, PublishNoticeError, PublishOptions, QoS};

    async fn check_fence(route: ConnectionRoute, deadline: Option<Duration>) {
        let (client, mut driver, mut rx) = setup(false, BUDGET);
        let observation = ConnectionObservation::default();
        driver.set_connection_observation(observation.clone());
        let lease = if route == ConnectionRoute::TemporaryTarget {
            Some(approve_temporary_target(&mut driver, &mut rx).await)
        } else {
            None
        };
        let ordered = cancel_after_admission(&mut driver, &mut rx, || {
            deadline
                .map_or_else(
                    || client.try_disconnect_after_queued(),
                    |duration| client.try_disconnect_after_queued_with_timeout(duration),
                )
                .unwrap()
        })
        .await;
        if let Some(duration) = deadline {
            tokio::time::advance(duration * 2).await;
        }
        let result = timeout(WAIT, driver.poll()).await.unwrap();
        let notice = timeout(WAIT, ordered.wait_async()).await.unwrap();
        let Err(ConnectionError::OrderedDisconnect(reason)) = result else {
            panic!("unexpected poll result {result:?}");
        };
        for error in [reason, notice.unwrap_err()] {
            if deadline.is_some() {
                assert!(matches!(error, DisconnectNoticeError::DisconnectTimeout));
            } else {
                assert!(matches!(error, DisconnectNoticeError::Redirected));
            }
        }
        assert_eq!(observation.snapshot().route, ConnectionRoute::Origin);
        assert_eq!(driver.options.client_id(), "origin");
        assert!(!driver.diagnostics().redirect.active);
        if let Some(lease) = lease {
            assert!(lease.upgrade().is_none());
        }
    }

    #[tokio::test]
    async fn ordered_shutdown_wins_over_a_cancelled_origin_approval() {
        check_fence(ConnectionRoute::Origin, None).await;
    }

    #[tokio::test]
    async fn ordered_shutdown_rolls_back_a_cancelled_nested_approval() {
        check_fence(ConnectionRoute::TemporaryTarget, None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn expired_fence_rolls_back_a_cancelled_nested_approval() {
        check_fence(
            ConnectionRoute::TemporaryTarget,
            Some(Duration::from_secs(1)),
        )
        .await;
    }

    #[tokio::test]
    async fn immediate_shutdown_supersedes_the_fence_and_releases_the_target() {
        let (client, mut driver, mut rx) = setup(false, BUDGET);
        let observation = ConnectionObservation::default();
        driver.set_connection_observation(observation.clone());
        let lease = approve_temporary_target(&mut driver, &mut rx).await;
        let (ordered, publish) = cancel_after_admission(&mut driver, &mut rx, || {
            let publish = client
                .try_publish_tracked(
                    "redirect/publish",
                    "pending",
                    PublishOptions::new(QoS::AtLeastOnce),
                )
                .unwrap();
            let ordered = client.try_disconnect_after_queued().unwrap();
            client.try_disconnect_now().unwrap();
            (ordered, publish)
        })
        .await;

        assert!(matches!(
            timeout(WAIT, driver.poll()).await.unwrap(),
            Err(ConnectionError::RequestsDone)
        ));
        assert!(matches!(
            timeout(WAIT, ordered.wait_async()).await.unwrap(),
            Err(DisconnectNoticeError::SupersededByImmediate)
        ));
        assert!(matches!(
            timeout(WAIT, publish.wait_async()).await.unwrap(),
            Err(PublishNoticeError::ShutdownSupersededByImmediate)
        ));
        assert!(lease.upgrade().is_none());
        assert!(!driver.diagnostics().redirect.active);
        assert_eq!(driver.options.client_id(), "origin");
        assert_eq!(observation.snapshot().route, ConnectionRoute::Origin);
    }
}

mod panic_containment {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::sync::Notify;

    #[derive(Clone, Copy)]
    enum Behavior {
        Pending,
        Ready,
        Panic,
    }

    #[derive(Default)]
    struct Probe {
        started: Notify,
        drops: AtomicUsize,
    }

    struct DecisionFuture {
        behavior: Behavior,
        probe: Arc<Probe>,
    }

    impl Future for DecisionFuture {
        type Output = rumqttc::RedirectPolicyResult;

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            self.probe.started.notify_one();
            match self.behavior {
                Behavior::Pending => Poll::Pending,
                Behavior::Ready => Poll::Ready(Ok(RedirectDecision::Reject)),
                Behavior::Panic => panic!("decision poll"),
            }
        }
    }

    impl Drop for DecisionFuture {
        fn drop(&mut self) {
            // A regression that drops during unwinding should fail the count
            // assertion below without aborting the entire test process.
            if !std::thread::panicking() {
                self.probe.drops.fetch_add(1, Ordering::Relaxed);
                panic!("decision destructor");
            }
        }
    }

    fn start(behavior: Behavior) -> (AsyncClient, EventLoop, Arc<Probe>) {
        let probe = Arc::new(Probe::default());
        let shared = Arc::clone(&probe);
        let policy =
            RedirectPolicy::new_async(NonZeroUsize::MIN, BUDGET, move |_| DecisionFuture {
                behavior,
                probe: Arc::clone(&shared),
            })
            .unwrap();
        let (client, driver) = setup_with_policy(false, policy);
        (client, driver, probe)
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_retains_its_reason() {
        let (_client, mut driver, probe) = start(Behavior::Pending);
        assert_failure(
            driver.poll().await.unwrap_err(),
            RedirectPolicyFailure::Timeout,
        );
        assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn cancelling_poll_still_reports_callback_failure_once() {
        let (_client, mut driver, probe) = start(Behavior::Pending);
        tokio::select! {
            result = driver.poll() => panic!("unexpected poll result {result:?}"),
            () = probe.started.notified() => {}
        }
        assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
        assert_failure(
            timeout(WAIT, driver.poll()).await.unwrap().unwrap_err(),
            RedirectPolicyFailure::Callback,
        );
    }

    async fn interrupt<T>(
        driver: &mut EventLoop,
        probe: &Probe,
        request: impl FnOnce() -> T,
    ) -> (ConnectionError, T) {
        let (result, admitted) = timeout(WAIT, async {
            tokio::join!(driver.poll(), async {
                probe.started.notified().await;
                request()
            })
        })
        .await
        .unwrap();
        assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
        (result.unwrap_err(), admitted)
    }

    #[tokio::test]
    async fn immediate_shutdown_completes() {
        let (client, mut driver, probe) = start(Behavior::Pending);
        let (error, ()) =
            interrupt(&mut driver, &probe, || client.try_disconnect_now().unwrap()).await;
        assert!(matches!(error, ConnectionError::RequestsDone));
    }

    #[cfg(feature = "ordered-shutdown")]
    #[tokio::test]
    async fn ordered_shutdown_retains_the_redirect_notice() {
        let (client, mut driver, probe) = start(Behavior::Pending);
        let (error, notice) = interrupt(&mut driver, &probe, || {
            client.try_disconnect_after_queued().unwrap()
        })
        .await;
        assert!(matches!(
            error,
            ConnectionError::OrderedDisconnect(rumqttc::DisconnectNoticeError::Redirected)
        ));
        assert!(matches!(
            timeout(WAIT, notice.wait_async()).await.unwrap(),
            Err(rumqttc::DisconnectNoticeError::Redirected)
        ));
    }

    #[cfg(feature = "session-recovery")]
    #[tokio::test]
    async fn recovery_keeps_the_pinned_identity() {
        let (_client, mut driver, probe) = start(Behavior::Pending);
        let gate = driver.session_recovery_gate();
        let (error, _) = interrupt(&mut driver, &probe, || gate.request().unwrap()).await;
        assert!(matches!(error, ConnectionError::SessionRecoveryPending));
        driver.abandon_session_for_recovery().await.unwrap();
        assert!(gate.identity_matches("origin", driver.options.session_store_scope()));
    }

    #[tokio::test]
    async fn factory_panic_reports_a_typed_failure() {
        let policy = RedirectPolicy::new_async(NonZeroUsize::MIN, BUDGET, |_| -> DecisionFuture {
            panic!("decision factory");
        })
        .unwrap();
        let (_client, mut driver) = setup_with_policy(false, policy);
        assert_failure(
            driver.poll().await.unwrap_err(),
            RedirectPolicyFailure::Panic,
        );
    }

    #[tokio::test]
    async fn ready_and_panicking_polls_report_a_typed_panic() {
        for behavior in [Behavior::Ready, Behavior::Panic] {
            let (_client, mut driver, probe) = start(behavior);
            assert_failure(
                driver.poll().await.unwrap_err(),
                RedirectPolicyFailure::Panic,
            );
            assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
        }
    }
}
