use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc::{
    AuthError, AuthFailureReason, AuthReasonCode, ConnectionError, Event, EventLoop, MqttOptions,
    Packet, PersistedSession, SessionStore, SessionStoreError, SessionStoreKey,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

#[path = "support/authority.rs"]
mod authority;
use authority::Authority;

// This is intentionally exhaustive: adding variants breaks pre-existing Rust consumers.
fn legacy_failure_name(reason: &AuthFailureReason) -> &'static str {
    match reason {
        AuthFailureReason::BrokerDisconnected(_) => "broker disconnected",
        AuthFailureReason::SessionReset => "session reset",
        AuthFailureReason::Redirected => "redirected",
        AuthFailureReason::ProtocolError => "protocol error",
        AuthFailureReason::AuthenticationFailed(_) => "authentication failed",
        AuthFailureReason::ConnectionClosed => "connection closed",
        AuthFailureReason::OverlappingReauth => "overlapping reauthentication",
        AuthFailureReason::MissingAuthenticationMethod => "missing method",
        AuthFailureReason::NoticeDropped => "notice dropped",
    }
}

#[test]
fn original_authentication_failure_matches_remain_exhaustive() {
    assert_eq!(
        legacy_failure_name(&AuthFailureReason::ConnectionClosed),
        "connection closed"
    );
}

async fn read_short_frame(peer: &mut DuplexStream) -> (u8, Vec<u8>) {
    let header = peer.read_u8().await.unwrap();
    let len = peer.read_u8().await.unwrap();
    assert!(len < 128);
    let mut body = vec![0; usize::from(len)];
    peer.read_exact(&mut body).await.unwrap();
    (header, body)
}

// These replies fail during both CONNECT and reauthentication. Before CONNACK
// only Continue is expected, even when property validation fails first.
const REJECTED_AUTH_REPLIES: &[(&[u8], AuthReasonCode)] = &[
    (b"\xf0\x02\x18\0", AuthReasonCode::Continue),
    (b"\xf0\x02\x19\0", AuthReasonCode::ReAuthenticate),
    (b"\xf0\0", AuthReasonCode::Success),
    (b"\xf0\x02\0\0", AuthReasonCode::Success),
    (b"\xf0\x06\0\x04\x1f\0\x01x", AuthReasonCode::Success), // Reason String alone.
    // Duplicate Authentication Method.
    (
        b"\xf0\x10\x18\x0e\x15\0\x04test\x15\0\x04test",
        AuthReasonCode::Continue,
    ),
    (
        b"\xf0\x10\x19\x0e\x15\0\x04test\x15\0\x04test",
        AuthReasonCode::ReAuthenticate,
    ),
    (
        b"\xf0\x10\0\x0e\x15\0\x04test\x15\0\x04test",
        AuthReasonCode::Success,
    ),
    // Only the client can initiate reauthentication, even with a valid method.
    (
        b"\xf0\x09\x19\x07\x15\0\x04test",
        AuthReasonCode::ReAuthenticate,
    ),
];

#[tokio::test]
async fn reauthentication_reports_auth_decode_errors_with_the_correct_disconnect_reason() {
    use rumqttc::{
        AsyncClient, AuthEvent, AuthExchangeKind, AuthNoticeError, StateError, mqttbytes,
    };

    let auth_errors = REJECTED_AUTH_REPLIES.iter().map(|(reply, _)| {
        (
            *reply,
            0x82,
            AuthNoticeError::ProtocolError,
            AuthFailureReason::ProtocolError,
        )
    });
    let other_errors: [(&[u8], u8, AuthNoticeError, AuthFailureReason); 2] = [
        (
            b"\x30\x03\x00\x00\x00", // PUBLISH with neither a Topic Name nor an alias.
            0x82,
            AuthNoticeError::ConnectionClosed,
            AuthFailureReason::ConnectionClosed,
        ),
        (
            b"\xf0\x01\x18", // AUTH Continue with no Property Length.
            0x81,
            AuthNoticeError::ConnectionClosed,
            AuthFailureReason::ConnectionClosed,
        ),
    ];

    for (reply, reason_code, expected_notice, expected_event) in auth_errors.chain(other_errors) {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (socket, mut peer) = tokio::io::duplex(1024);
            let socket = Mutex::new(Some(socket));
            let mut options = MqttOptions::new("tracked-auth", "localhost");
            options
                .set_keep_alive(0)
                .set_authentication_method(Some("test".into()))
                .set_socket_connector(move |_, _| {
                    let socket = socket.lock().unwrap().take().unwrap();
                    async move { Ok(socket) }
                });
            let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
            peer.write_all(b"\x20\x0a\x00\x00\x07\x15\x00\x04test")
                .await
                .unwrap();
            while !matches!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::ConnAck(_))
            ) {}
            assert_eq!(read_short_frame(&mut peer).await.0, 0x10);

            let notice = client.reauth_tracked(None).await.unwrap();
            let broker = async {
                let (header, body) = read_short_frame(&mut peer).await;
                assert_eq!((header, body[0]), (0xf0, 0x19));
                peer.write_all(reply).await.unwrap();
                assert_eq!(
                    read_short_frame(&mut peer).await,
                    (0xe0, vec![reason_code, 0])
                );
            };
            let client = async {
                let mut failure = None;
                let error = loop {
                    match eventloop.poll().await {
                        Ok(Event::Auth(AuthEvent::Failed {
                            kind,
                            method,
                            reason,
                        })) => {
                            assert_eq!(kind, AuthExchangeKind::Reauthentication);
                            assert_eq!(method, "test");
                            assert!(failure.replace(reason).is_none());
                        }
                        Ok(_) => {}
                        Err(error) => break error,
                    }
                };
                assert_eq!(failure, Some(expected_event));
                assert_eq!(notice.wait_async().await, Err(expected_notice));
                assert!(matches!(
                    (reason_code, error),
                    (
                        0x81,
                        ConnectionError::MqttState(StateError::Deserialization(
                            mqttbytes::Error::MalformedPacket
                        ))
                    ) | (
                        0x82,
                        ConnectionError::MqttState(StateError::Deserialization(
                            mqttbytes::Error::ProtocolError
                        ))
                    )
                ));
            };
            tokio::join!(broker, client);
        })
        .await
        .unwrap();
    }
}

type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SessionStoreError>> + Send + 'a>>;

#[derive(Debug)]
struct SlowClear {
    deadline: Arc<Mutex<Option<tokio::time::Instant>>>,
    clears: Arc<AtomicUsize>,
}

impl SessionStore for SlowClear {
    fn load<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, Option<PersistedSession>> {
        Box::pin(async { Ok(None) })
    }

    fn save<'a>(&'a self, _: &'a SessionStoreKey, _: &'a PersistedSession) -> StoreFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn clear<'a>(&'a self, _: &'a SessionStoreKey) -> StoreFuture<'a, ()> {
        let deadline = self.deadline.lock().unwrap().expect("connector has run");
        Box::pin(async move {
            tokio::time::sleep_until(deadline + Duration::from_secs(1)).await;
            self.clears.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    }
}

#[tokio::test]
async fn initial_authentication_reports_auth_protocol_errors_to_authenticator() {
    use rumqttc::{StateError, mqttbytes};

    // AUTH Success with the negotiated method is valid only during reauthentication.
    let success = (
        b"\xf0\x09\0\x07\x15\0\x04test".as_slice(),
        AuthReasonCode::Success,
    );
    for (reply, reason) in REJECTED_AUTH_REPLIES.iter().chain([&success]) {
        tokio::time::timeout(Duration::from_secs(3), async {
            let authority = Arc::new(Authority::default());
            let (socket, mut peer) = tokio::io::duplex(1024);
            let socket = Mutex::new(Some(socket));
            let mut options = MqttOptions::new("initial-auth", "localhost");
            options
                .set_authentication_method(Some("test".into()))
                .set_async_authenticator(authority.clone())
                .set_socket_connector(move |_, _| {
                    let socket = socket.lock().unwrap().take().unwrap();
                    async move { Ok(socket) }
                });
            let mut eventloop = EventLoop::new(options, 1);
            let broker = async {
                assert_eq!(read_short_frame(&mut peer).await.0, 0x10);
                peer.write_all(reply).await.unwrap();
                assert_eq!(read_short_frame(&mut peer).await, (0xe0, vec![0x82, 0]));
            };
            let ((), result) = tokio::join!(broker, eventloop.poll());
            if *reason != AuthReasonCode::Continue {
                assert!(matches!(result, Err(ConnectionError::AuthProcessingError)));
            } else {
                assert!(matches!(
                    result,
                    Err(ConnectionError::MqttState(StateError::Deserialization(
                        mqttbytes::Error::ProtocolError
                    )))
                ));
            }
            assert_eq!(authority.successes.load(Ordering::Relaxed), 0);
            let failures = authority.failures.lock().unwrap();
            assert!(matches!(
                failures.as_slice(),
                [AuthError::Failed(message)] if message == "authentication protocol error"
            ));
        })
        .await
        .unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum Authentication {
    None,
    Raw,
    Synchronous,
    AsynchronousWithoutMethod,
    Asynchronous,
}

async fn connect_after_slow_store(authentication: Authentication) {
    let (socket, mut peer) = tokio::io::duplex(4096);
    let socket = Arc::new(Mutex::new(Some(socket)));
    let deadline = Arc::new(Mutex::new(None));
    let connector_deadline = deadline.clone();
    let clears = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(Authority::default());
    let synchronous = Arc::new(Mutex::new(Authority::default()));
    let mut options = MqttOptions::new("auth-store", "localhost");
    options
        .set_connect_timeout(Duration::from_secs(1))
        .set_session_store(SlowClear {
            deadline: deadline.clone(),
            clears: clears.clone(),
        })
        .set_socket_connector(move |_, network_options| {
            *connector_deadline.lock().unwrap() =
                network_options.connection_deadline().map(Into::into);
            let socket = socket.lock().unwrap().take().unwrap();
            async move { Ok::<_, std::io::Error>(socket) }
        });
    let has_method = matches!(
        authentication,
        Authentication::Raw | Authentication::Synchronous | Authentication::Asynchronous
    );
    if has_method {
        options.set_authentication_method(Some("test".into()));
        peer.write_all(b"\x20\x0a\x00\x00\x07\x15\x00\x04test")
            .await
            .unwrap();
    } else {
        peer.write_all(b"\x20\x03\x00\x00\x00").await.unwrap();
    }
    match authentication {
        Authentication::Synchronous => {
            options.set_authenticator(synchronous.clone());
        }
        Authentication::Asynchronous | Authentication::AsynchronousWithoutMethod => {
            options.set_async_authenticator(authority.clone());
        }
        Authentication::None | Authentication::Raw => {}
    }
    let mut eventloop = EventLoop::new(options, 1);
    if matches!(authentication, Authentication::Asynchronous) {
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::Timeout(_))
        ));
        assert!(!eventloop.diagnostics().connected);
        assert_eq!(authority.failures.lock().unwrap().len(), 1);
        assert!(!eventloop.state.events.iter().any(|event| matches!(
            event,
            Event::Incoming(Packet::ConnAck(_)) | Event::Auth(rumqttc::AuthEvent::Succeeded { .. })
        )));
    } else {
        loop {
            match eventloop.poll().await.unwrap() {
                Event::Incoming(Packet::ConnAck(_)) => break,
                Event::Auth(_) => {}
                event => panic!("unexpected connection event: {event:?}"),
            }
        }
        assert!(eventloop.diagnostics().connected);
        assert!(authority.failures.lock().unwrap().is_empty());
    }
    assert_eq!(authority.successes.load(Ordering::Relaxed), 0);
    assert_eq!(
        synchronous
            .lock()
            .unwrap()
            .successes
            .load(Ordering::Relaxed),
        usize::from(matches!(authentication, Authentication::Synchronous))
    );
    assert_eq!(clears.load(Ordering::Relaxed), 1);
    assert!(tokio::time::Instant::now() > deadline.lock().unwrap().unwrap());
}

#[tokio::test(start_paused = true)]
async fn slow_session_reconciliation_does_not_timeout_without_an_async_exchange() {
    for authentication in [
        Authentication::None,
        Authentication::Raw,
        Authentication::Synchronous,
        Authentication::AsynchronousWithoutMethod,
    ] {
        connect_after_slow_store(authentication).await;
    }
}

#[tokio::test(start_paused = true)]
async fn slow_session_reconciliation_cannot_extend_async_authentication_deadline() {
    connect_after_slow_store(Authentication::Asynchronous).await;
}

#[tokio::test(start_paused = true)]
async fn ordinary_connections_still_timeout_while_waiting_for_connack() {
    let (socket, _peer) = tokio::io::duplex(4096);
    let socket = Arc::new(Mutex::new(Some(socket)));
    let mut options = MqttOptions::new("timeout", "localhost");
    options
        .set_connect_timeout(Duration::from_secs(1))
        .set_socket_connector(move |_, _| {
            let socket = socket.lock().unwrap().take().unwrap();
            async move { Ok::<_, std::io::Error>(socket) }
        });
    let mut eventloop = EventLoop::new(options, 1);
    assert!(matches!(
        eventloop.poll().await,
        Err(ConnectionError::Timeout(_))
    ));
    assert!(!eventloop.diagnostics().connected);
}
