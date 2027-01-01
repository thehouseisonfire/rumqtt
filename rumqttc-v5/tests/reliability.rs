use matches::assert_matches;
use std::collections::VecDeque;
use std::future::Future;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::{task, time};

#[path = "support/authority.rs"]
mod authority;
mod broker;

use broker::{Broker as TestBroker, ConnectBehavior};
use rumqttc::mqttbytes::v5::{ConnAck, ConnectReturnCode, Packet};
use rumqttc::*;

const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
const PHASE_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE_EARLY_TOLERANCE: Duration = Duration::from_secs(1);
const KEEP_ALIVE_LATE_TOLERANCE: Duration = Duration::from_secs(2);
const PERSISTENT_SESSION_EXPIRY: u32 = 60;

#[derive(Clone, Debug)]
struct MemorySessionStore {
    session: Arc<Mutex<Option<PersistedSession>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreOperation {
    Load,
    Save,
    Clear,
}

#[derive(Debug)]
struct FaultStoreState {
    session: Option<PersistedSession>,
    failures: VecDeque<StoreOperation>,
    save_release: Option<Arc<tokio::sync::Notify>>,
    defer_clear: bool,
    calls: Vec<StoreOperation>,
}

#[derive(Clone, Debug)]
struct FaultSessionStore {
    state: Arc<Mutex<FaultStoreState>>,
}

impl FaultSessionStore {
    fn new(session: Option<PersistedSession>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FaultStoreState {
                session,
                failures: VecDeque::new(),
                save_release: None,
                defer_clear: false,
                calls: Vec::new(),
            })),
        }
    }

    fn fail_next(&self, operation: StoreOperation) {
        self.state.lock().unwrap().failures.push_back(operation);
    }

    fn current(&self) -> Option<PersistedSession> {
        self.state.lock().unwrap().session.clone()
    }

    fn calls(&self) -> Vec<StoreOperation> {
        self.state.lock().unwrap().calls.clone()
    }

    fn begin(&self, operation: StoreOperation) -> Result<(), SessionStoreError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(operation);
        if state.failures.front() == Some(&operation) {
            state.failures.pop_front();
            return Err(std::io::Error::other(format!("injected {operation:?} failure")).into());
        }
        Ok(())
    }
}

impl SessionStore for FaultSessionStore {
    fn load<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<PersistedSession>, SessionStoreError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.begin(StoreOperation::Load)?;
            Ok(self.current())
        })
    }

    fn save<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
        session: &'a PersistedSession,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.begin(StoreOperation::Save)?;
            let release = self.state.lock().unwrap().save_release.clone();
            if let Some(release) = release {
                release.notified().await;
            }
            self.state.lock().unwrap().session = Some(session.clone());
            Ok(())
        })
    }

    fn clear<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.begin(StoreOperation::Clear)?;
            if self.state.lock().unwrap().defer_clear {
                task::yield_now().await;
            }
            self.state.lock().unwrap().session = None;
            Ok(())
        })
    }
}

impl MemorySessionStore {
    fn new(session: Option<PersistedSession>) -> Self {
        Self {
            session: Arc::new(Mutex::new(session)),
        }
    }

    fn current(&self) -> Option<PersistedSession> {
        self.session.lock().unwrap().clone()
    }
}

impl SessionStore for MemorySessionStore {
    fn load<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<PersistedSession>, SessionStoreError>> + Send + 'a>,
    > {
        Box::pin(async move { Ok(self.session.lock().unwrap().clone()) })
    }

    fn save<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
        session: &'a PersistedSession,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            *self.session.lock().unwrap() = Some(session.clone());
            Ok(())
        })
    }

    fn clear<'a>(
        &'a self,
        _key: &'a SessionStoreKey,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            *self.session.lock().unwrap() = None;
            Ok(())
        })
    }
}

fn persisted_qos1_session(client_id: &str) -> PersistedSession {
    persisted_qos1_session_with_pkid(client_id, 1)
}

fn persisted_qos1_session_with_pkid(client_id: &str, pkid: u16) -> PersistedSession {
    PersistedSession {
        format_version: 2,
        client_id: client_id.to_owned(),
        clean_start: false,
        session_expiry_interval: Some(PERSISTENT_SESSION_EXPIRY),
        outgoing_inflight_upper_limit: None,
        ack_mode: PersistedAckMode::Automatic,
        replay: vec![PersistedRequest::Publish(PersistedPublish {
            dup: true,
            qos: PersistedQoS::AtLeastOnce,
            retain: false,
            topic: b"hello/world".to_vec(),
            pkid,
            payload: vec![9, 1, 2, 3],
            properties: None,
        })],
        incoming_qos2: Vec::new(),
    }
}

async fn reserve_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn listener_on(port: u16) -> TcpListener {
    TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .unwrap()
}

async fn start_requests(count: u8, qos: QoS, delay: u64, client: AsyncClient) {
    for i in 1..=count {
        let topic = "hello/world".to_owned();
        let payload = vec![i, 1, 2, 3];

        client
            .publish(topic, payload, PublishOptions::new(qos))
            .await
            .expect("test publish should be queued");
        time::sleep(Duration::from_secs(delay)).await;
    }
}

async fn run(eventloop: &mut EventLoop, reconnect: bool) -> Result<(), ConnectionError> {
    'reconnect: loop {
        loop {
            let polled = eventloop.poll().await;
            println!("Polled = {polled:?}");
            match polled {
                Ok(_) => {}
                Err(_) if reconnect => continue 'reconnect,
                Err(error) => return Err(error),
            }
        }
    }
}

async fn poll_ignoring_connect_races(eventloop: &mut EventLoop) -> Result<Event, ConnectionError> {
    loop {
        match eventloop.poll().await {
            Err(ConnectionError::Io(error)) if error.kind() == ErrorKind::ConnectionRefused => {}
            value => return value,
        }
    }
}

fn assert_keep_alive_interval(elapsed: Duration, keep_alive: u16) {
    let expected = Duration::from_secs(u64::from(keep_alive));
    let lower = expected.saturating_sub(KEEP_ALIVE_EARLY_TOLERANCE);
    let upper = expected + KEEP_ALIVE_LATE_TOLERANCE;

    assert!(
        elapsed >= lower && elapsed <= upper,
        "keepalive interval out of bounds: expected {lower:?}..={upper:?}, got {elapsed:?}"
    );
}

#[tokio::test]
async fn connection_should_timeout_on_time() {
    let (listener, port) = reserve_listener().await;

    task::spawn(async move {
        let _broker = TestBroker::from_listener(listener, ConnectBehavior::StallAfterConnect).await;
        time::sleep(Duration::from_secs(10)).await;
    });

    time::sleep(Duration::from_secs(1)).await;
    let options = MqttOptions::new("dummy", ("127.0.0.1", port));
    let mut eventloop = EventLoop::new(options, 5);

    let start = Instant::now();
    let poll = eventloop.poll().await;
    let elapsed = start.elapsed();

    assert_matches!(poll, Err(ConnectionError::Timeout(_)));
    assert!(
        elapsed >= Duration::from_secs(5) && elapsed <= Duration::from_secs(7),
        "connect timeout should respect the configured timeout, got {elapsed:?}"
    );
}

#[tokio::test]
async fn idle_connection_triggers_pings_on_time() {
    let keep_alive = 1;
    let (listener, port) = reserve_listener().await;

    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(keep_alive);

    task::spawn(async move {
        let mut eventloop = EventLoop::new(options, 5);
        run(&mut eventloop, false).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let mut count = 0;
    let mut start = Instant::now();

    for _ in 0..3 {
        let packet = broker.read_packet().await.unwrap();
        match packet {
            Packet::PingReq => {
                count += 1;
                assert_keep_alive_interval(start.elapsed(), keep_alive);
                broker.pingresp().await;
                start = Instant::now();
            }
            packet => panic!("Expecting ping, received {packet:?}"),
        }
    }

    assert_eq!(count, 3);
}

#[tokio::test]
async fn regular_outgoing_packets_do_not_delay_keepalive_ping() {
    let keep_alive = 2;
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(keep_alive);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let publisher = client.clone();

    task::spawn(async move {
        start_requests(4, QoS::AtMostOnce, 1, publisher).await;
    });

    let eventloop_task = task::spawn(async move { run(&mut eventloop, false).await });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let mut publishes = 0;
    let mut pings = 0;
    let mut last_ping_at = Instant::now();

    while publishes < 4 {
        match broker.tick().await {
            Event::Incoming(Incoming::Publish(_)) => publishes += 1,
            Event::Incoming(Incoming::PingReq) => {
                assert_keep_alive_interval(last_ping_at.elapsed(), keep_alive);
                last_ping_at = Instant::now();
                pings += 1;
                broker.pingresp().await;
            }
            event => panic!("unexpected event during active traffic: {event:?}"),
        }
    }
    assert!(pings > 0, "active traffic suppressed periodic PINGREQs");

    match broker.tick().await {
        Event::Incoming(Incoming::PingReq) => {
            assert_keep_alive_interval(last_ping_at.elapsed(), keep_alive);
            broker.pingresp().await;
        }
        event => panic!("expected periodic PINGREQ after traffic stopped, got {event:?}"),
    }

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );
}

#[tokio::test]
async fn some_incoming_and_no_outgoing_should_trigger_pings_on_time() {
    let keep_alive = 5;
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(keep_alive);

    let eventloop_task = task::spawn(async move {
        let mut eventloop = EventLoop::new(options, 5);
        run(&mut eventloop, false).await
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let mut count = 0;

    broker.spawn_publishes(10, QoS::AtMostOnce, 1);

    let mut start = Instant::now();
    loop {
        let event = broker.tick().await;

        if matches!(event, Event::Incoming(Incoming::PingReq)) {
            count += 1;
            assert_keep_alive_interval(start.elapsed(), keep_alive);
            broker.pingresp().await;
            if count == 3 {
                break;
            }

            start = Instant::now();
        }
    }

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );

    assert_eq!(count, 3);
}

#[tokio::test]
async fn automatic_protocol_responses_do_not_delay_keepalive_ping() {
    let keep_alive = 3;
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(keep_alive);

    let eventloop_task = task::spawn(async move {
        let mut eventloop = EventLoop::new(options, 5);
        run(&mut eventloop, false).await
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    broker.spawn_publishes(5, QoS::AtLeastOnce, 1);

    let mut pubacks = 0;
    let mut pings = 0;
    let mut last_ping_at = Instant::now();

    while pubacks < 5 {
        match broker.tick().await {
            Event::Incoming(Incoming::PubAck(_)) => pubacks += 1,
            Event::Outgoing(_) => {}
            Event::Incoming(Incoming::PingReq) => {
                assert_keep_alive_interval(last_ping_at.elapsed(), keep_alive);
                last_ping_at = Instant::now();
                pings += 1;
                broker.pingresp().await;
            }
            event => panic!("unexpected event during active traffic: {event:?}"),
        }
    }
    assert!(pings > 0, "active traffic suppressed periodic PINGREQs");

    match broker.tick().await {
        Event::Incoming(Incoming::PingReq) => {
            assert_keep_alive_interval(last_ping_at.elapsed(), keep_alive);
            broker.pingresp().await;
        }
        event => panic!("expected periodic PINGREQ after traffic stopped, got {event:?}"),
    }

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );
}

#[tokio::test]
async fn same_task_bounded_forwarding_self_blocks_after_buffered_burst() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("same-task-bounded-forwarding", ("127.0.0.1", port));
    options.set_keep_alive(0).set_read_batch_size(8);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(3).build();
    let broker = task::spawn(async move {
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await
    });

    let connack = time::timeout(SETUP_TIMEOUT, eventloop.poll())
        .await
        .expect("connection setup timed out")
        .expect("connection setup failed");
    assert_matches!(connack, Event::Incoming(Packet::ConnAck(_)));

    let mut broker = broker.await.expect("broker task panicked");
    broker.publish_burst(8, QoS::AtMostOnce).await;

    for forwarded in 1..=3 {
        let event = time::timeout(PHASE_TIMEOUT, eventloop.poll())
            .await
            .expect("buffered publish poll timed out")
            .expect("buffered publish poll failed");
        assert_matches!(event, Event::Incoming(Packet::Publish(_)));
        client
            .publish(
                "forwarded/topic",
                [forwarded],
                PublishOptions::new(QoS::AtMostOnce),
            )
            .await
            .expect("request channel should still have capacity");
    }

    let event = time::timeout(PHASE_TIMEOUT, eventloop.poll())
        .await
        .expect("fourth buffered publish poll timed out")
        .expect("fourth buffered publish poll failed");
    assert_matches!(event, Event::Incoming(Packet::Publish(_)));
    assert!(
        time::timeout(
            Duration::from_millis(100),
            client.publish("forwarded/topic", [4], PublishOptions::new(QoS::AtMostOnce),),
        )
        .await
        .is_err(),
        "same-task publish should wait because only the suspended event loop can free capacity"
    );

    let diagnostics = eventloop.diagnostics();
    assert_eq!(diagnostics.queues.requests_rx_len, 3);
    assert_eq!(diagnostics.queues.queued_len, 0);
    assert_eq!(diagnostics.config.effective_read_batch_size, 8);
    assert!(!eventloop.state.events.is_empty());
}

#[tokio::test]
async fn default_capacity_qos1_burst_is_acked_before_same_task_forwarding_blocks() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("default-qos1-forwarding", ("127.0.0.1", port));
    options.set_keep_alive(0);

    let (client, mut eventloop) = AsyncClient::builder(options).build();
    let broker = task::spawn(async move {
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await
    });

    time::timeout(SETUP_TIMEOUT, eventloop.poll())
        .await
        .expect("connection setup timed out")
        .expect("connection setup failed");
    assert_eq!(
        eventloop.diagnostics().config.effective_read_batch_size,
        128
    );

    let mut broker = broker.await.expect("broker task panicked");
    broker.publish_burst(12, QoS::AtLeastOnce).await;

    let mut event = time::timeout(PHASE_TIMEOUT, eventloop.poll())
        .await
        .expect("initial burst poll timed out")
        .expect("initial burst poll failed");

    for expected_pkid in 1..=12 {
        let ack = time::timeout(PHASE_TIMEOUT, broker.tick())
            .await
            .expect("automatic PUBACK timed out");
        assert_matches!(
            ack,
            Event::Incoming(Packet::PubAck(PubAck { pkid, .. })) if pkid == expected_pkid
        );
    }

    let mut forwarded = 0;
    loop {
        if matches!(event, Event::Incoming(Packet::Publish(_))) {
            forwarded += 1;
            let publish = client.publish(
                "forwarded/topic",
                [forwarded],
                PublishOptions::new(QoS::AtLeastOnce),
            );
            if forwarded == 11 {
                assert!(
                    time::timeout(Duration::from_millis(100), publish)
                        .await
                        .is_err(),
                    "eleventh forward should wait for default channel capacity"
                );
                break;
            }
            publish.await.expect("forward should fit before capacity");
        }

        event = time::timeout(PHASE_TIMEOUT, eventloop.poll())
            .await
            .expect("buffered event poll timed out")
            .expect("buffered event poll failed");
    }

    let diagnostics = eventloop.diagnostics();
    assert_eq!(diagnostics.queues.requests_rx_len, 10);
    assert_eq!(diagnostics.queues.queued_len, 0);
    assert_eq!(diagnostics.config.effective_read_batch_size, 16);
    assert!(!eventloop.state.events.is_empty());
}

#[tokio::test]
async fn try_publish_keeps_same_task_forwarding_pollable_under_buffered_burst() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("same-task-try-forwarding", ("127.0.0.1", port));
    options.set_keep_alive(0).set_read_batch_size(8);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(3).build();
    let broker = task::spawn(async move {
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await
    });

    time::timeout(SETUP_TIMEOUT, eventloop.poll())
        .await
        .expect("connection setup timed out")
        .expect("connection setup failed");

    let mut broker = broker.await.expect("broker task panicked");
    broker.publish_burst(8, QoS::AtMostOnce).await;

    let mut accepted = 0;
    let mut dropped = 0;
    for payload in 1..=8 {
        let event = time::timeout(PHASE_TIMEOUT, eventloop.poll())
            .await
            .expect("buffered publish poll timed out")
            .expect("buffered publish poll failed");
        assert_matches!(event, Event::Incoming(Packet::Publish(_)));

        match client.try_publish(
            "forwarded/topic",
            [payload],
            PublishOptions::new(QoS::AtMostOnce),
        ) {
            Ok(()) => accepted += 1,
            Err(ClientError::RequestChannelFull(_)) => dropped += 1,
            Err(error) => panic!("unexpected try_publish error: {error:?}"),
        }
    }

    assert_eq!((accepted, dropped), (3, 5));
}

#[tokio::test]
async fn detects_halfopen_connections_in_the_second_ping_request() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(5);

    task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        broker.blackhole().await;
    });

    time::sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    let mut eventloop = EventLoop::new(options, 5);
    loop {
        if let Err(error) = eventloop.poll().await {
            match error {
                ConnectionError::MqttState(StateError::AwaitPingResp) => break,
                value => panic!("Expecting pingresp error. Found = {value:?}"),
            }
        }
    }

    assert_eq!(start.elapsed().as_secs(), 10);
}

#[tokio::test]
async fn requests_are_blocked_after_max_inflight_queue_size() {
    let inflight = 5;
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(inflight);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    task::spawn(async move {
        start_requests(10, QoS::AtLeastOnce, 1, client).await;
    });

    task::spawn(async move {
        run(&mut eventloop, false).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    for i in 1..=10 {
        let packet = broker.read_publish().await;

        if i > inflight {
            assert!(packet.is_none());
        }
    }
}

#[tokio::test]
async fn requests_are_recovered_after_inflight_queue_size_falls_below_max() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(3);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();

    task::spawn(async move {
        start_requests(5, QoS::AtLeastOnce, 1, client).await;
        time::sleep(Duration::from_secs(60)).await;
    });

    task::spawn(async move {
        run(&mut eventloop, true).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    assert!(broker.read_publish().await.is_some());
    assert!(broker.read_publish().await.is_some());
    assert!(broker.read_publish().await.is_some());
    assert!(broker.read_publish().await.is_none());

    broker.ack(1).await;
    assert!(broker.read_publish().await.is_some());
    assert!(broker.read_publish().await.is_none());

    broker.ack(2).await;
    assert!(broker.read_publish().await.is_some());
    assert!(broker.read_publish().await.is_none());
}

#[tokio::test]
async fn bounded_publish_backpressure_is_preserved_while_inflight_is_full() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(1);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(0).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    client
        .publish("test/topic", "first", PublishOptions::new(QoS::AtLeastOnce))
        .await
        .unwrap();
    let first = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("missing first publish");

    client
        .publish(
            "test/topic",
            "second",
            PublishOptions::new(QoS::AtLeastOnce),
        )
        .await
        .unwrap();

    let mut third = task::spawn({
        let client = client.clone();
        async move {
            client
                .publish("test/topic", "third", PublishOptions::new(QoS::AtLeastOnce))
                .await
        }
    });

    assert!(
        time::timeout(Duration::from_millis(100), &mut third)
            .await
            .is_err(),
        "bounded publish should wait while a queued QoS publish is blocked"
    );

    broker.ack(first.pkid).await;
    third
        .await
        .expect("third publish task panicked")
        .expect("third publish failed");

    let second = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("missing second publish after ack");
    assert_eq!(second.payload.as_ref(), b"second");

    drop(client);
    eventloop_task.abort();
    match eventloop_task.await {
        Ok(Ok(())) | Err(_) => {}
        Ok(Err(error)) => panic!("eventloop task should not fail: {error:?}"),
    }
}

#[tokio::test]
async fn control_request_bypasses_blocked_publish_without_ack_progress() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(1);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(0).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    client
        .publish("test/topic", "first", PublishOptions::new(QoS::AtLeastOnce))
        .await
        .unwrap();
    let first = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("missing first publish");

    client
        .publish(
            "test/topic",
            "second",
            PublishOptions::new(QoS::AtLeastOnce),
        )
        .await
        .unwrap();
    client
        .subscribe("control/topic", QoS::AtMostOnce)
        .await
        .unwrap();

    match time::timeout(PHASE_TIMEOUT, broker.tick())
        .await
        .expect("timed out waiting for control request behind blocked publish")
    {
        Event::Incoming(Packet::Subscribe(subscribe)) => {
            assert_eq!(subscribe.filters[0].path, "control/topic");
            assert_ne!(subscribe.pkid, first.pkid);
        }
        event => panic!("expected subscribe to bypass blocked publish, got {event:?}"),
    }

    drop(client);
    eventloop_task.abort();
    match eventloop_task.await {
        Ok(Ok(())) | Err(_) => {}
        Ok(Err(error)) => panic!("eventloop task should not fail: {error:?}"),
    }
}

#[tokio::test]
async fn tracked_unsubscribe_bypasses_blocked_publish_without_ack_progress() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(1);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(0).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    client
        .publish("test/topic", "first", PublishOptions::new(QoS::AtLeastOnce))
        .await
        .unwrap();
    let first = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("missing first publish");

    client
        .publish(
            "test/topic",
            "second",
            PublishOptions::new(QoS::AtLeastOnce),
        )
        .await
        .unwrap();
    let _notice = client
        .unsubscribe_tracked("control/topic")
        .await
        .expect("tracked unsubscribe should queue on control channel");

    match time::timeout(PHASE_TIMEOUT, broker.tick())
        .await
        .expect("timed out waiting for tracked unsubscribe behind blocked publish")
    {
        Event::Incoming(Packet::Unsubscribe(unsubscribe)) => {
            assert_eq!(unsubscribe.filters[0], "control/topic");
            assert_ne!(unsubscribe.pkid, first.pkid);
        }
        event => panic!("expected tracked unsubscribe to bypass blocked publish, got {event:?}"),
    }

    drop(client);
    eventloop_task.abort();
    match eventloop_task.await {
        Ok(Ok(())) | Err(_) => {}
        Ok(Err(error)) => panic!("eventloop task should not fail: {error:?}"),
    }
}

#[tokio::test]
async fn blocked_publish_uses_available_packet_id_after_out_of_order_acks() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_outgoing_inflight_upper_limit(4);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let (out_of_order_acks_tx, out_of_order_acks_rx) = oneshot::channel::<()>();
    let (ack_first_tx, ack_first_rx) = oneshot::channel::<()>();
    let (stop_broker_tx, mut stop_broker_rx) = oneshot::channel::<()>();

    let requests = task::spawn(async move {
        start_requests(15, QoS::AtLeastOnce, 0, client).await;
    });

    let broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;

        let packets = broker
            .wait_for_n_publishes(4, SETUP_TIMEOUT)
            .await
            .expect("didn't receive initial publishes");
        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(
                packet.payload[0],
                u8::try_from(index + 1).expect("test payload index fits in u8")
            );
        }

        broker.ack_many(&[3, 4]).await;
        out_of_order_acks_tx
            .send(())
            .expect("eventloop task already exited");
        let packet = broker
            .read_publish_with_timeout(PHASE_TIMEOUT)
            .await
            .expect("missing publish after freeing outgoing quota");
        assert_eq!(packet.pkid, 5);
        assert_eq!(packet.payload[0], 5);
        broker.ack(packet.pkid).await;
        ack_first_rx.await.expect("ack release signal dropped");

        loop {
            tokio::select! {
                _ = &mut stop_broker_rx => break,
                packet = broker.read_packet() => {
                    if let Some(Packet::Publish(publish)) = packet {
                        broker.ack(publish.pkid).await;
                    }
                }
            }
        }
    });

    // Sends 4 requests. The 5th request should advance through the full packet
    // identifier namespace after out-of-order acknowledgements free quota.
    time::timeout(TEST_TIMEOUT, async {
        loop {
            let event = poll_ignoring_connect_races(&mut eventloop)
                .await
                .expect("poll should not fail");
            println!("Poll = {event:?}");
            if event == Event::Outgoing(Outgoing::Publish(4)) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for initial publishes");

    out_of_order_acks_rx
        .await
        .expect("broker task already exited");

    let mut acked = 0;
    let mut reused_available_pkid = false;
    time::timeout(TEST_TIMEOUT, async {
        while acked < 2 || !reused_available_pkid {
            let event = poll_ignoring_connect_races(&mut eventloop)
                .await
                .expect("poll should not fail");
            println!("Poll = {event:?}");
            match event {
                Event::Incoming(Packet::PubAck(_)) => acked += 1,
                Event::Outgoing(Outgoing::Publish(pkid)) => {
                    assert_eq!(pkid, 5);
                    reused_available_pkid = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for out-of-order acknowledgements and packet id reuse");

    ack_first_tx.send(()).expect("broker task already exited");

    stop_broker_tx.send(()).expect("broker task already exited");
    broker.await.unwrap();
    requests.abort();
}

#[tokio::test]
async fn blocked_publish_does_not_trigger_collision_timeout_while_keepalive_progresses() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_outgoing_inflight_upper_limit(4)
        .set_keep_alive(1);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(10).build();
    let requests = task::spawn(async move {
        start_requests(6, QoS::AtLeastOnce, 0, client).await;
    });

    let broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        let packets = broker
            .wait_for_n_publishes(4, SETUP_TIMEOUT)
            .await
            .expect("didn't receive initial inflight publishes");

        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(
                packet.payload[0],
                u8::try_from(index + 1).expect("test payload index fits in u8")
            );
        }

        let mut pings = 0;
        time::timeout(TEST_TIMEOUT, async {
            while pings < 2 {
                match broker.read_packet().await {
                    Some(Packet::PingReq) => {
                        pings += 1;
                        broker.pingresp().await;
                    }
                    Some(Packet::Publish(publish)) => {
                        panic!("unexpected publish while packet ids 1 and 2 are still in use: {publish:?}")
                    }
                    Some(_) => {}
                    None => panic!("broker connection closed before keepalive progress"),
                }
            }
        })
        .await
        .expect("didn't observe keepalive pings");
    });

    let mut publishes = 0;
    let mut pings = 0;
    time::timeout(TEST_TIMEOUT, async {
        while pings < 2 {
            match poll_ignoring_connect_races(&mut eventloop).await {
                Ok(Event::Outgoing(Outgoing::Publish(pkid))) => {
                    publishes += 1;
                    assert!(
                        publishes <= 4,
                        "unexpected publish with packet id {pkid} while packet ids 1 and 2 are still in use"
                    );
                }
                Ok(Event::Outgoing(Outgoing::PingReq)) => pings += 1,
                Ok(event) => println!("Poll = {event:?}"),
                Err(ConnectionError::MqttState(StateError::CollisionTimeout)) => {
                    panic!("blocked publish should not enter collision timeout state")
                }
                Err(error) => panic!("poll failed while waiting for keepalive progress: {error:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for keepalive progress");

    broker.await.unwrap();
    requests.abort();
}

#[tokio::test]
async fn next_poll_after_connect_failure_reconnects() {
    let (listener, port) = reserve_listener().await;
    let options = MqttOptions::new("dummy", ("127.0.0.1", port));

    task::spawn(async move {
        let _broker =
            TestBroker::from_listener(listener, ConnectBehavior::RefuseBadUserNamePassword).await;
        let listener = listener_on(port).await;
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        time::sleep(Duration::from_secs(15)).await;
    });

    time::sleep(Duration::from_secs(1)).await;
    let mut eventloop = EventLoop::new(options, 5);

    match eventloop.poll().await {
        Err(ConnectionError::ConnectionRefused(ConnectReturnCode::BadUserNamePassword)) => {}
        value => panic!("Expected bad username password error. Found = {value:?}"),
    }

    match eventloop.poll().await {
        Ok(Event::Incoming(Packet::ConnAck(ConnAck {
            code: ConnectReturnCode::Success,
            session_present: false,
            properties: None,
        }))) => {}
        value => panic!("Expected ConnAck Success. Found = {value:?}"),
    }
}

#[tokio::test]
async fn refused_connack_with_session_present_is_protocol_error() {
    let (listener, port) = reserve_listener().await;
    let options = MqttOptions::new("dummy", ("127.0.0.1", port));

    let broker = task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::RefuseBadUserNamePasswordWithSessionPresent,
        )
        .await;
    });

    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let err = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for malformed refused CONNACK")
        .unwrap_err();

    assert_matches!(
        err,
        ConnectionError::MqttState(StateError::Deserialization(
            rumqttc::mqttbytes::Error::ProtocolError
        ))
    );
    broker.await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum MatrixLocalState {
    Matching,
    Missing,
    Incompatible,
}

#[derive(Clone, Copy, Debug)]
enum MatrixOutcome {
    Resume { pkid: u16 },
    ResetAndAdmitFresh,
    BrokerOnly,
    RejectSessionState,
    RejectCheckpoint,
}

#[derive(Clone, Copy, Debug)]
struct RecoveryBoundaryCase {
    name: &'static str,
    clean_start: bool,
    session_present: bool,
    local_state: MatrixLocalState,
    policy: BrokerSessionResumePolicy,
    outcome: MatrixOutcome,
}

#[tokio::test]
async fn recovery_boundary_matrix_reconciles_connack_before_admitting_work() {
    const CASES: &[RecoveryBoundaryCase] = &[
        RecoveryBoundaryCase {
            name: "clean_start_discards_matching_checkpoint",
            clean_start: true,
            session_present: false,
            local_state: MatrixLocalState::Matching,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::ResetAndAdmitFresh,
        },
        RecoveryBoundaryCase {
            name: "clean_start_rejects_session_present",
            clean_start: true,
            session_present: true,
            local_state: MatrixLocalState::Matching,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::RejectSessionState,
        },
        RecoveryBoundaryCase {
            name: "matching_checkpoint_resumes",
            clean_start: false,
            session_present: true,
            local_state: MatrixLocalState::Matching,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::Resume { pkid: 7 },
        },
        RecoveryBoundaryCase {
            name: "missing_broker_session_discards_matching_checkpoint",
            clean_start: false,
            session_present: false,
            local_state: MatrixLocalState::Matching,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::ResetAndAdmitFresh,
        },
        RecoveryBoundaryCase {
            name: "strict_mode_rejects_broker_only_session",
            clean_start: false,
            session_present: true,
            local_state: MatrixLocalState::Missing,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::RejectSessionState,
        },
        RecoveryBoundaryCase {
            name: "compatibility_mode_accepts_broker_only_session",
            clean_start: false,
            session_present: true,
            local_state: MatrixLocalState::Missing,
            policy: BrokerSessionResumePolicy::AllowBrokerOnly,
            outcome: MatrixOutcome::BrokerOnly,
        },
        RecoveryBoundaryCase {
            name: "incompatible_checkpoint_fails_before_connect",
            clean_start: false,
            session_present: true,
            local_state: MatrixLocalState::Incompatible,
            policy: BrokerSessionResumePolicy::Strict,
            outcome: MatrixOutcome::RejectCheckpoint,
        },
    ];

    for case in CASES {
        let (listener, port) = reserve_listener().await;
        let checkpoint = match case.local_state {
            MatrixLocalState::Matching => {
                Some(persisted_qos1_session_with_pkid("matrix-client", 7))
            }
            MatrixLocalState::Missing => None,
            MatrixLocalState::Incompatible => {
                Some(persisted_qos1_session_with_pkid("different-client", 7))
            }
        };
        let store = MemorySessionStore::new(checkpoint);
        let mut options = MqttOptions::new("matrix-client", ("127.0.0.1", port));
        options
            .set_clean_start(case.clean_start)
            .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
            .set_broker_session_resume_policy(case.policy)
            .set_session_store(store.clone());

        let broker = if matches!(case.outcome, MatrixOutcome::RejectCheckpoint) {
            drop(listener);
            None
        } else {
            let session_present = case.session_present;
            Some(task::spawn(async move {
                let mut broker = TestBroker::from_listener(
                    listener,
                    ConnectBehavior::AcceptExplicit {
                        session_present,
                        session_expiry_interval: None,
                    },
                )
                .await;
                match broker
                    .read_packet_with_timeout(Duration::from_millis(500))
                    .await
                {
                    Some(Packet::Publish(publish)) => Some(publish),
                    None => None,
                    Some(packet) => panic!("unexpected recovery matrix packet: {packet:?}"),
                }
            }))
        };

        let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
        let first = time::timeout(TEST_TIMEOUT, eventloop.poll())
            .await
            .unwrap_or_else(|_| panic!("{}: first poll timed out", case.name));

        match case.outcome {
            MatrixOutcome::Resume { pkid } => {
                assert_matches!(
                    first,
                    Ok(Event::Incoming(Packet::ConnAck(ConnAck {
                        session_present: true,
                        ..
                    })))
                );
                let replay_event = time::timeout(TEST_TIMEOUT, eventloop.poll())
                    .await
                    .unwrap_or_else(|_| panic!("{}: replay poll timed out", case.name))
                    .unwrap();
                assert_eq!(
                    replay_event,
                    Event::Outgoing(Outgoing::Publish(pkid)),
                    "{}",
                    case.name
                );
                let publish = broker
                    .unwrap()
                    .await
                    .unwrap()
                    .expect("expected replayed publish");
                assert_eq!(publish.pkid, pkid, "{}", case.name);
                assert!(publish.dup, "{}: replay must set DUP=1", case.name);
                assert!(store.current().is_some(), "{}", case.name);
            }
            MatrixOutcome::ResetAndAdmitFresh => {
                assert_matches!(
                    first,
                    Ok(Event::Incoming(Packet::ConnAck(ConnAck {
                        session_present: false,
                        ..
                    })))
                );
                assert!(
                    store.current().is_none(),
                    "{}: stale checkpoint retained",
                    case.name
                );
                client
                    .publish(
                        "matrix/fresh",
                        "fresh",
                        PublishOptions::new(QoS::AtLeastOnce),
                    )
                    .await
                    .unwrap();
                let fresh_event = time::timeout(TEST_TIMEOUT, eventloop.poll())
                    .await
                    .unwrap_or_else(|_| panic!("{}: fresh work poll timed out", case.name))
                    .unwrap();
                assert_eq!(
                    fresh_event,
                    Event::Outgoing(Outgoing::Publish(1)),
                    "{}",
                    case.name
                );
                let publish = broker
                    .unwrap()
                    .await
                    .unwrap()
                    .expect("expected fresh publish");
                assert_eq!(publish.pkid, 1, "{}", case.name);
                assert!(
                    !publish.dup,
                    "{}: first transmission must set DUP=0",
                    case.name
                );
            }
            MatrixOutcome::BrokerOnly => {
                assert_matches!(
                    first,
                    Ok(Event::Incoming(Packet::ConnAck(ConnAck {
                        session_present: true,
                        ..
                    })))
                );
                let notice = client
                    .publish_tracked(
                        "matrix/broker-only",
                        "must-not-be-sent",
                        PublishOptions::new(QoS::AtLeastOnce),
                    )
                    .await
                    .expect("queue tracked broker-only publish");
                let poll_task = task::spawn(async move { eventloop.poll().await });
                assert_eq!(
                    time::timeout(TEST_TIMEOUT, notice.wait_async())
                        .await
                        .expect("broker-only rejection notice timed out")
                        .unwrap_err(),
                    PublishNoticeError::BrokerOnlySessionResume
                );
                assert!(broker.unwrap().await.unwrap().is_none(), "{}", case.name);
                poll_task.abort();
                assert!(
                    poll_task.await.is_err(),
                    "broker-only poll task should remain pending after local rejection"
                );
            }
            MatrixOutcome::RejectSessionState => {
                assert_matches!(first, Err(ConnectionError::SessionStateMismatch { .. }));
                assert!(broker.unwrap().await.unwrap().is_none(), "{}", case.name);
            }
            MatrixOutcome::RejectCheckpoint => {
                assert_matches!(first, Err(ConnectionError::SessionRestore(_)));
                assert!(store.current().is_some(), "{}", case.name);
            }
        }
    }
}

#[tokio::test]
async fn checkpoint_load_failure_prevents_connect_and_preserves_durable_state() {
    let (listener, port) = reserve_listener().await;
    let checkpoint = persisted_qos1_session_with_pkid("load-failure", 7);
    let store = FaultSessionStore::new(Some(checkpoint.clone()));
    store.fail_next(StoreOperation::Load);
    let mut options = MqttOptions::new("load-failure", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());
    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();

    let error = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("load failure poll timed out")
        .unwrap_err();

    assert_matches!(error, ConnectionError::SessionStore(_));
    assert_eq!(store.current(), Some(checkpoint));
    assert_eq!(store.calls(), vec![StoreOperation::Load]);
    assert!(
        time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "load failure must occur before the client opens a broker connection"
    );
}

#[tokio::test]
async fn fresh_session_clear_failure_blocks_reload_and_fresh_admission_until_retry() {
    let (listener, port) = reserve_listener().await;
    let store = FaultSessionStore::new(Some(persisted_qos1_session_with_pkid("clear-failure", 7)));
    store.fail_next(StoreOperation::Clear);
    let mut options = MqttOptions::new("clear-failure", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();

    let first_broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::AcceptExplicit {
                session_present: false,
                session_expiry_interval: None,
            },
        )
        .await;
        match broker
            .read_packet_with_timeout(Duration::from_millis(300))
            .await
        {
            Some(Packet::Publish(publish)) => Some(publish),
            None => None,
            Some(packet) => panic!("unexpected packet while clear was failing: {packet:?}"),
        }
    });

    let error = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("clear failure poll timed out")
        .unwrap_err();
    assert_matches!(error, ConnectionError::SessionStore(_));
    assert!(first_broker.await.unwrap().is_none());
    assert!(store.current().is_some());
    assert_eq!(
        store.calls(),
        vec![StoreOperation::Load, StoreOperation::Clear]
    );

    let listener = listener_on(port).await;
    let second_broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::AcceptExplicit {
                session_present: false,
                session_expiry_interval: None,
            },
        )
        .await;
        match broker
            .read_packet_with_timeout(Duration::from_secs(2))
            .await
        {
            Some(Packet::Publish(publish)) => Some(publish),
            None => None,
            Some(packet) => panic!("unexpected packet after clear retry: {packet:?}"),
        }
    });

    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("clear retry poll timed out")
        .unwrap();
    assert_matches!(
        event,
        Event::Incoming(Packet::ConnAck(ConnAck {
            session_present: false,
            ..
        }))
    );
    assert!(store.current().is_none());
    assert_eq!(
        store.calls(),
        vec![
            StoreOperation::Load,
            StoreOperation::Clear,
            StoreOperation::Clear,
            StoreOperation::Clear,
        ]
    );

    client
        .publish(
            "clear-failure/fresh",
            "fresh",
            PublishOptions::new(QoS::AtLeastOnce),
        )
        .await
        .unwrap();
    assert_eq!(
        time::timeout(TEST_TIMEOUT, eventloop.poll())
            .await
            .expect("fresh publish poll timed out")
            .unwrap(),
        Event::Outgoing(Outgoing::Publish(1))
    );
    let publish = second_broker
        .await
        .unwrap()
        .expect("fresh publish should be admitted after clear retry");
    assert_eq!(publish.pkid, 1);
    assert!(!publish.dup);
}

#[tokio::test]
async fn clean_start_false_rejects_session_present_without_local_state() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY));

    let broker = task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: true,
            },
        )
        .await;
    });

    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let err = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for CONNACK mismatch")
        .unwrap_err();

    assert_matches!(
        err,
        ConnectionError::SessionStateMismatch {
            clean_start: false,
            session_present: true
        }
    );
    assert!(eventloop.diagnostics().session.connack.is_none());
    broker.await.unwrap();
}

#[tokio::test]
async fn broker_only_session_resume_compatibility_mode_accepts_session_present() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);

    let broker = task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: true,
            },
        )
        .await;
        time::sleep(Duration::from_secs(1)).await;
    });

    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for CONNACK")
        .unwrap();

    assert_matches!(
        event,
        Event::Incoming(Packet::ConnAck(ConnAck {
            code: ConnectReturnCode::Success,
            session_present: true,
            properties: None,
        }))
    );
    let session = eventloop.diagnostics().session.connack.unwrap();
    assert!(session.raw_session_present);
    assert!(session.session_resumed);
    assert_eq!(
        session.diagnostic,
        Some(rumqttc::ConnAckDiagnostic::BrokerOnlySessionResume)
    );
    eventloop.clean();
    assert!(eventloop.diagnostics().session.connack.is_none());
    broker.await.unwrap();
}

#[tokio::test]
async fn checkpoint_restore_invalidates_previously_queued_manual_acks() {
    let (listener, port) = reserve_listener().await;
    let mut session = persisted_qos1_session("dummy");
    session.ack_mode = PersistedAckMode::Manual;
    session.replay.clear();
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_ack_mode(AckMode::Manual)
        .set_session_store(MemorySessionStore::new(Some(session)));
    let broker = task::spawn(TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: true,
        },
    ));
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(2).build();
    let mut publish = Publish::new("before", QoS::AtLeastOnce, "old", None);
    publish.pkid = 7;
    eventloop
        .state
        .handle_incoming_packet(Packet::Publish(publish))
        .unwrap();
    let Some(Event::Incoming(Packet::Publish(delivery))) = eventloop.state.events.pop_front()
    else {
        panic!("expected local delivery");
    };
    let ack = client.prepare_delivery_ack(&delivery).unwrap();
    client.try_ack_delivery(&ack).unwrap();

    assert!(
        matches!(time::timeout(TEST_TIMEOUT, eventloop.poll()).await.unwrap().unwrap(), Event::Incoming(Packet::ConnAck(c)) if c.session_present)
    );
    let _broker = broker.await.unwrap();
    // The next control should reach the wire without sending the obsolete PUBACK.
    client.try_subscribe("after", QoS::AtMostOnce).unwrap();
    assert!(matches!(
        time::timeout(TEST_TIMEOUT, eventloop.poll())
            .await
            .unwrap()
            .unwrap(),
        Event::Outgoing(Outgoing::Subscribe(_))
    ));
}

#[tokio::test]
async fn restored_version_two_checkpoint_replays_qos1_with_a_high_packet_identifier() {
    let (listener, port) = reserve_listener().await;
    let pkid = u16::MAX;
    let checkpoint = persisted_qos1_session_with_pkid("dummy", pkid);
    let bytes = checkpoint.encode().unwrap();
    let store = MemorySessionStore::new(Some(PersistedSession::decode(&bytes).unwrap()));
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());

    let broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: true,
            },
        )
        .await;
        broker
            .read_publish()
            .await
            .expect("restored publish should be replayed")
    });

    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for restored CONNACK")
        .unwrap();
    assert_matches!(
        event,
        Event::Incoming(Packet::ConnAck(ConnAck {
            code: ConnectReturnCode::Success,
            session_present: true,
            properties: None,
        }))
    );

    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for restored replay event")
        .unwrap();
    assert_matches!(event, Event::Outgoing(Outgoing::Publish(id)) if id == pkid);

    let publish = broker.await.unwrap();
    assert_eq!(publish.pkid, pkid);
    assert!(publish.dup);
    assert_eq!(publish.payload.as_ref(), &[9, 1, 2, 3]);
    assert_eq!(store.current().unwrap().encode().unwrap(), bytes);
}

fn checkpoint_publish_mut(
    checkpoint: &mut PersistedSession,
    index: usize,
) -> &mut PersistedPublish {
    let PersistedRequest::Publish(publish) = &mut checkpoint.replay[index] else {
        panic!("expected a PUBLISH at replay index {index}");
    };
    publish
}

fn publish_properties_with_format(indicator: u8) -> PersistedPublishProperties {
    PersistedPublishProperties {
        payload_format_indicator: Some(indicator),
        message_expiry_interval: None,
        response_topic: None,
        correlation_data: None,
        user_properties: Vec::new(),
        subscription_identifiers: Vec::new(),
        content_type: None,
    }
}

fn checkpoint_with_invalid_publish(
    client_id: &str,
    pkid: u16,
    qos: PersistedQoS,
) -> PersistedSession {
    let mut checkpoint = persisted_qos1_session_with_pkid(client_id, pkid);
    let publish = checkpoint_publish_mut(&mut checkpoint, 0);
    publish.qos = qos;
    publish.properties = Some(publish_properties_with_format(2));
    checkpoint
}

fn checkpoint_with_surviving_publish(client_id: &str) -> PersistedSession {
    let mut checkpoint = checkpoint_with_invalid_publish(client_id, 7, PersistedQoS::AtLeastOnce);
    checkpoint
        .replay
        .extend(persisted_qos1_session(client_id).replay);
    checkpoint
}

fn replay_options(checkpoint: PersistedSession) -> (FaultSessionStore, MqttOptions, ReplayPeers) {
    let mut options = MqttOptions::new(checkpoint.client_id.clone(), "origin.example");
    let store = FaultSessionStore::new(Some(checkpoint));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone())
        .set_socket_connector(move |_, _| {
            let (socket, peer) = tokio::io::duplex(4096);
            tx.send(peer).unwrap();
            async move { Ok(socket) }
        });
    (store, options, ReplayPeers(rx))
}

struct ReplayPeers(tokio::sync::mpsc::UnboundedReceiver<tokio::io::DuplexStream>);

impl ReplayPeers {
    async fn connect(&mut self, behavior: ConnectBehavior) -> TestBroker {
        TestBroker::from_socket(self.0.recv().await.unwrap(), behavior).await
    }

    async fn redirect(&mut self) -> TestBroker {
        self.redirect_with_reason(RedirectReason::UseAnotherServer)
            .await
    }

    async fn redirect_with_reason(&mut self, reason: RedirectReason) -> TestBroker {
        let mut broker = self.connect(ConnectBehavior::StallAfterConnect).await;
        // CONNACK with a Server Reference for the redirect target.
        let mut frame = *b"\x20\x14\x00\x9c\x11\x1c\x00\x0etarget.example";
        if reason == RedirectReason::ServerMoved {
            frame[3] = 0x9d;
        }
        broker.framed.raw_connack(&frame).await.unwrap();
        broker
    }

    #[cfg(feature = "ordered-shutdown")]
    async fn refuse_target_and_resume_origin(&mut self, driver: &mut EventLoop) -> TestBroker {
        let (error, _target) = tokio::join!(
            driver.poll(),
            self.connect(ConnectBehavior::RefuseBadUserNamePassword)
        );
        assert_matches!(error, Err(ConnectionError::Redirect(_)));
        let (event, broker) = tokio::join!(driver.poll(), self.resume());
        assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        broker
    }

    async fn resume(&mut self) -> TestBroker {
        self.connect(ConnectBehavior::Accept {
            session_saved: true,
        })
        .await
    }
}

fn redirect_to_checkpoint(options: &mut MqttOptions, target: Arc<FaultSessionStore>) {
    options
        .set_session_store_scope("origin")
        .set_redirect_policy(RedirectPolicy::new(
            std::num::NonZeroUsize::new(1).unwrap(),
            move |context| {
                let profile = RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::tcp(),
                )
                .unwrap()
                .client_id(RedirectClientId::Reuse)
                .session(RedirectSession::Reuse {
                    store_scope: "target".into(),
                })
                .session_store_arc(target.clone());
                RedirectDecision::follow(profile)
            },
        ));
}

async fn cancel_connect_and_clean(driver: &mut EventLoop, peers: &mut ReplayPeers) {
    tokio::select! {
        event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
        _broker = peers.connect(ConnectBehavior::StallAfterConnect) => {}
    }
    driver.clean();
    let session = driver.diagnostics().session;
    assert!(!session.local_session_state_matches_client_id);
    assert!(!session.session_store_loaded);
}

async fn check_filtered_replay_identity_change(change_identity: impl FnOnce(&mut MqttOptions)) {
    let (store, options, mut peers) = replay_options(checkpoint_with_surviving_publish("first"));
    let (client, mut driver) = AsyncClient::builder(options).build();
    let notice = client
        .try_publish_tracked("first/only", "queued", PublishOptions::at_least_once())
        .unwrap();

    time::timeout(TEST_TIMEOUT, async {
        cancel_connect_and_clean(&mut driver, &mut peers).await;
        assert_eq!(driver.pending_len(), 1);
        change_identity(&mut driver.options);
        // Keep the store instance unchanged and supply the checkpoint for the new key.
        let checkpoint = persisted_qos1_session_with_pkid(&driver.options.client_id(), 9);
        store.state.lock().unwrap().session = Some(checkpoint);
        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
        assert_eq!(driver.pending_len(), 1);
        assert_matches!(
            notice.wait_async().await,
            Err(PublishNoticeError::SessionReset)
        );
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(9)))
        );
        let publish = broker.read_publish().await.unwrap();
        assert!(publish.dup);
        assert_eq!(publish.pkid, 9);
        assert!(driver.pending_is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn filtered_replay_client_id_change_discards_pending_work_after_cancelled_connect() {
    check_filtered_replay_identity_change(|options| {
        options.set_client_id("second".into());
    })
    .await;
}

#[tokio::test]
async fn filtered_replay_scope_change_discards_pending_work_after_cancelled_connect() {
    check_filtered_replay_identity_change(|options| {
        options.set_session_store_scope("other");
    })
    .await;
}

#[tokio::test]
async fn filtered_replay_same_identity_keeps_pending_work_after_cancelled_connect() {
    let (store, options, mut peers) = replay_options(checkpoint_with_surviving_publish("first"));
    let (client, mut driver) = AsyncClient::builder(options).build();
    let notice = client
        .try_publish_tracked("first/only", "queued", PublishOptions::at_least_once())
        .unwrap();

    time::timeout(TEST_TIMEOUT, async {
        cancel_connect_and_clean(&mut driver, &mut peers).await;
        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_eq!(
            store.calls(),
            [
                StoreOperation::Load,
                StoreOperation::Load,
                StoreOperation::Save
            ]
        );
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(1)))
        );
        let replay = broker.read_publish().await.unwrap();
        assert!(replay.dup);
        assert_eq!(replay.pkid, 1);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(_)))
        );
        let queued = broker.read_publish().await.unwrap();
        assert!(!queued.dup);
        assert_eq!(queued.topic.as_ref(), b"first/only");
        broker.ack(queued.pkid).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
        assert_matches!(
            notice.wait_async().await,
            Ok(PublishResult::Qos1(ack)) if ack.pkid == queued.pkid
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn live_store_replacement_keeps_negotiated_publish_admission() {
    use rumqttc::mqttbytes::v5::PublishProperties;

    let (store, options, mut peers) = replay_options(persisted_qos1_session("live"));
    store.state.lock().unwrap().session = None;
    let builder = AsyncClient::builder(options)
        .publish_admission_policy(PublishAdmissionPolicy::RequireNegotiatedCapabilities);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        // Admission reserves the maximum topic length for an alias-only publish.
        max_bytes: usize::from(u16::MAX) + 1024,
    });
    let (client, mut driver) = builder.build();
    let alias = |id| {
        PublishOptions::at_least_once().properties(PublishProperties {
            topic_alias: Some(id),
            ..Default::default()
        })
    };
    time::timeout(TEST_TIMEOUT, async {
        let (event, mut broker) = tokio::join!(driver.poll(), async {
            let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
            // Maximum QoS 1, Topic Alias Maximum 2.
            broker
                .framed
                .raw_connack(&[0x20, 8, 0, 0, 5, 0x24, 1, 0x22, 0, 2])
                .await
                .unwrap();
            broker
        });
        assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(_))));
        client.try_publish("sent", "first", alias(1)).unwrap();
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(_)))
        );
        let sent = broker.read_publish().await.unwrap();
        broker.ack(sent.pkid).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));

        let queued = client
            .try_publish_tracked("queued", "second", alias(2))
            .unwrap();
        driver
            .options
            .set_session_store(FaultSessionStore::new(None));
        driver.reset_session_state();
        assert_matches!(
            queued.wait_async().await,
            Err(PublishNoticeError::SessionReset)
        );
        assert_matches!(
            client.try_publish("test", "rejected", PublishOptions::exactly_once()),
            Err(ClientError::PublishAdmissionRejected {
                reason: PublishAdmissionError::MaximumQos {
                    maximum: QoS::AtLeastOnce,
                    ..
                },
                ..
            })
        );
        assert_matches!(
            client.try_publish("", "unsent", alias(2)),
            Err(ClientError::PublishAdmissionRejected {
                reason: PublishAdmissionError::TopicAliasUnmapped(2),
                ..
            })
        );
        client.try_publish("", "accepted", alias(1)).unwrap();
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(_)))
        );
        let accepted = broker.read_publish().await.unwrap();
        assert_eq!(accepted.payload.as_ref(), b"accepted");
        broker.ack(accepted.pkid).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn checkpoint_after_connected_reset_replays_each_publish_once() {
    let (store, options, mut peers) = replay_options(persisted_qos1_session("reset"));
    store.state.lock().unwrap().session = None;
    let builder = AsyncClient::builder(options);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        max_bytes: 1024,
    });
    let (client, mut driver) = builder.build();
    time::timeout(TEST_TIMEOUT, async {
        let (event, mut broker) = tokio::join!(
            driver.poll(),
            peers.connect(ConnectBehavior::Accept {
                session_saved: false
            })
        );
        assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(_))));
        driver.reset_session_state();
        let notice = client
            .try_publish_tracked("reset", "once", PublishOptions::at_least_once())
            .unwrap();
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(_)))
        );
        let original = broker.read_publish().await.unwrap();
        drop(broker);
        assert!(driver.poll().await.is_err());
        assert_eq!(driver.pending_len(), 1);
        assert_eq!(store.current().unwrap().replay.len(), 1);
        let calls = store.calls();

        let (event, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_eq!(store.calls(), calls);
        assert_eq!(driver.pending_len(), 1);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(_)))
        );
        let replay = broker.read_publish().await.unwrap();
        assert!(replay.dup);
        assert_eq!(replay.pkid, original.pkid);
        broker.ack(replay.pkid).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
        assert_matches!(notice.wait_async().await, Ok(PublishResult::Qos1(_)));
        assert!(driver.pending_is_empty());
        assert!(store.current().unwrap().replay.is_empty());
        #[cfg(feature = "bounded-publish")]
        assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fresh_session_after_cancelled_connect_preserves_only_channel_requests() {
    for clean in [false, true] {
        let (store, options, mut peers) = replay_options(persisted_qos1_session("fresh"));
        store.state.lock().unwrap().session = None;
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let notice = tokio::select! {
                event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
                _broker = peers.connect(ConnectBehavior::StallAfterConnect) => {
                    client
                        .try_publish_tracked("fresh", "queued", PublishOptions::at_least_once())
                        .unwrap()
                }
            };
            if clean {
                driver.clean();
            }
            let (result, mut broker) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::Accept {
                    session_saved: false
                })
            );
            assert_matches!(
                result, Ok(Event::Incoming(Packet::ConnAck(ack))) if !ack.session_present
            );
            if clean {
                assert_matches!(
                    notice.wait_async().await,
                    Err(PublishNoticeError::SessionReset)
                );
            } else {
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Publish(_)))
                );
                let publish = broker.read_publish().await.unwrap();
                assert!(!publish.dup);
                broker.ack(publish.pkid).await;
                assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
                assert_matches!(notice.wait_async().await, Ok(PublishResult::Qos1(_)));
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn filtered_replay_cancellation_cannot_authorize_resume_if_the_checkpoint_disappears() {
    let (store, options, mut peers) = replay_options(checkpoint_with_surviving_publish("first"));
    let (_client, mut driver) = AsyncClient::builder(options).build();

    time::timeout(TEST_TIMEOUT, async {
        cancel_connect_and_clean(&mut driver, &mut peers).await;
        store.state.lock().unwrap().session = None;
        let (result, _broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(
            result,
            Err(ConnectionError::SessionStateMismatch {
                session_present: true,
                ..
            })
        );
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
        assert_eq!(driver.diagnostics().outbound.packet_identifiers_in_use, 0);
    })
    .await
    .unwrap();
}

async fn check_same_key_store_replacement(clear_first: bool) {
    let (first, options, mut peers) = replay_options(persisted_qos1_session_with_pkid("shared", 2));
    let second = FaultSessionStore::new(Some(persisted_qos1_session_with_pkid("shared", 8)));
    let builder = AsyncClient::builder(options.clone());
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        max_bytes: 1024,
    });
    let (_client, mut driver) = builder.build();
    if clear_first {
        driver.reset_session_state();
    }
    driver.options.set_session_store(second.clone());
    time::timeout(TEST_TIMEOUT, async {
        let (result, _second) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        driver.clean();
        assert_eq!(driver.pending_len(), 1);

        driver.options = options;
        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_eq!(second.calls(), [StoreOperation::Load]);
        if clear_first {
            assert_eq!(first.calls(), [StoreOperation::Clear]);
            assert_matches!(
                result,
                Err(ConnectionError::SessionStateMismatch { session_present: true, .. })
            );
            assert!(driver.pending_is_empty());
            assert_eq!(driver.diagnostics().outbound.packet_identifiers_in_use, 0);
            assert!(first.current().is_none());
        } else {
            assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
            assert_eq!(first.calls(), [StoreOperation::Load]);
            assert_eq!(driver.diagnostics().outbound.packet_identifiers_in_use, 1);
            assert_matches!(driver.poll().await, Ok(Event::Outgoing(Outgoing::Publish(2))));
            let publish = broker.read_publish().await.unwrap();
            assert!(publish.dup);
            assert_eq!(publish.pkid, 2);
            assert!(driver.pending_is_empty());
        }
    }).await.unwrap();
}

#[tokio::test]
async fn same_key_store_replacement_retires_channel_work_before_reserving_replay() {
    let (store, options, mut peers) = replay_options(persisted_qos1_session("shared"));
    store.state.lock().unwrap().session = None;
    let builder = AsyncClient::builder(options);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        max_bytes: 1024,
    });
    let (client, mut driver) = builder.build();
    time::timeout(TEST_TIMEOUT, async {
        let (publish, subscription) = tokio::select! {
            event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
            _broker = peers.connect(ConnectBehavior::StallAfterConnect) => (
                client.try_publish_tracked("original/only", "queued", PublishOptions::at_least_once()).unwrap(),
                client.try_subscribe_tracked("original/#", QoS::AtLeastOnce).unwrap(),
            )
        };
        assert!(driver.pending_is_empty());
        assert_eq!(driver.diagnostics().queues.requests_rx_len, 1);
        assert_eq!(driver.diagnostics().queues.control_requests_rx_len, 1);
        let replacement = persisted_qos1_session_with_pkid("shared", 9);
        driver.options.set_session_store(MemorySessionStore::new(Some(replacement)));
        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_matches!(publish.wait_async().await, Err(PublishNoticeError::SessionReset));
        assert_matches!(subscription.wait_async().await, Err(SubscribeNoticeError::SessionReset));
        assert_matches!(driver.poll().await, Ok(Event::Outgoing(Outgoing::Publish(9))));
        let replay = broker.read_publish().await.unwrap();
        assert!(replay.dup);
        assert_eq!(replay.pkid, 9);
        broker.ack(9).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
        #[cfg(feature = "bounded-publish")]
        assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 0);
        assert_eq!(store.calls(), [StoreOperation::Load]);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn same_key_store_replacement_before_explicit_reset_retires_only_old_requests() {
    let mut options = MqttOptions::new("shared", "origin.example");
    options.set_session_store(MemorySessionStore::new(None));
    let (client, mut driver) = AsyncClient::builder(options).build();
    let old = client
        .try_publish_tracked("original", "old", PublishOptions::at_least_once())
        .unwrap();
    driver
        .options
        .set_session_store(MemorySessionStore::new(None));
    driver.reset_session_state();
    assert_matches!(
        time::timeout(SETUP_TIMEOUT, old.wait_async())
            .await
            .unwrap(),
        Err(PublishNoticeError::SessionReset)
    );
    client
        .try_publish("replacement", "new", PublishOptions::at_least_once())
        .unwrap();
    assert_eq!(driver.diagnostics().queues.requests_rx_len, 1);
}

#[tokio::test]
async fn same_key_store_replacement_loads_only_the_selected_checkpoint() {
    check_same_key_store_replacement(false).await;
}

#[tokio::test]
async fn same_key_store_replacement_invalidates_replay_before_retrying_clear() {
    check_same_key_store_replacement(true).await;
}

#[test]
fn pending_checkpoint_clear_follows_the_store_scope_and_client_id() {
    let mut options = MqttOptions::new("first", "origin.example");
    options.set_session_store(FaultSessionStore::new(None));
    let (_client, mut driver) = AsyncClient::builder(options.clone()).build();
    driver.reset_session_state();
    assert!(driver.diagnostics().session.session_store_clear_pending);

    driver.options.set_session_store_scope("other");
    assert!(!driver.diagnostics().session.session_store_clear_pending);
    driver
        .options
        .clear_session_store_scope()
        .set_client_id("second".into());
    assert!(!driver.diagnostics().session.session_store_clear_pending);
    driver
        .options
        .set_client_id("first".into())
        .set_session_store(FaultSessionStore::new(None));
    assert!(!driver.diagnostics().session.session_store_clear_pending);

    driver.options = options;
    assert!(driver.diagnostics().session.session_store_clear_pending);
}

#[tokio::test]
async fn failed_target_clear_never_clears_the_filtered_origin_checkpoint() {
    let (origin, mut options, mut peers) =
        replay_options(checkpoint_with_surviving_publish("redirect"));
    let target = Arc::new(FaultSessionStore::new(Some(persisted_qos1_session(
        "redirect",
    ))));
    target.fail_next(StoreOperation::Clear);
    redirect_to_checkpoint(&mut options, target.clone());
    let (_client, mut driver) = AsyncClient::builder(options).build();

    time::timeout(TEST_TIMEOUT, async {
        let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
        assert_matches!(result, Ok(Event::Redirect(_)));
        let (result, _target) = tokio::join!(
            driver.poll(),
            peers.connect(ConnectBehavior::Accept {
                session_saved: false
            })
        );
        assert_matches!(
            result,
            Err(ConnectionError::Redirect(error))
                if matches!(error.failure, RedirectFailure::FollowFailed(_))
        );
        assert_eq!(
            target.calls(),
            [StoreOperation::Load, StoreOperation::Clear]
        );
        assert!(!driver.diagnostics().session.session_store_clear_pending);

        // Revisiting the target must retry its mandatory clear before it can load stale bytes.
        let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
        assert_matches!(result, Ok(Event::Redirect(_)));
        assert!(driver.diagnostics().session.session_store_clear_pending);
        let (result, _target) = tokio::join!(
            driver.poll(),
            peers.connect(ConnectBehavior::RefuseBadUserNamePassword)
        );
        assert_matches!(result, Err(ConnectionError::Redirect(_)));
        assert_eq!(
            target.calls(),
            [
                StoreOperation::Load,
                StoreOperation::Clear,
                StoreOperation::Clear
            ]
        );
        assert!(target.current().is_none());

        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_eq!(
            origin.calls(),
            [
                StoreOperation::Load,
                StoreOperation::Load,
                StoreOperation::Load,
                StoreOperation::Save
            ]
        );
        assert_eq!(origin.current().unwrap().replay.len(), 1);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(1)))
        );
        let publish = broker.read_publish().await.unwrap();
        assert!(publish.dup);
        assert_eq!(publish.pkid, 1);
    })
    .await
    .unwrap();
}

#[cfg(feature = "bounded-publish")]
#[tokio::test]
async fn rejected_redirect_releases_filtered_target_budget_before_restoring_origin() {
    let (origin, mut options, mut peers) =
        replay_options(persisted_qos1_session_with_pkid("redirect", 5));
    let target = Arc::new(FaultSessionStore::new(Some(
        checkpoint_with_surviving_publish("redirect"),
    )));
    redirect_to_checkpoint(&mut options, target.clone());
    let (client, mut driver) = AsyncClient::builder(options)
        .publish_budget(PublishBudgetLimits {
            max_outstanding: 1,
            max_bytes: 1024,
        })
        .build();

    time::timeout(TEST_TIMEOUT, async {
        let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
        assert_matches!(result, Ok(Event::Redirect(_)));
        let (result, _target) = tokio::join!(driver.poll(), peers.redirect());
        assert_matches!(
            result,
            Err(ConnectionError::Redirect(error))
                if matches!(error.failure, RedirectFailure::AttemptLimit)
        );
        assert_eq!(target.calls(), [StoreOperation::Load]);
        assert_eq!(driver.pending_len(), 1);
        let budget = client.publish_budget_snapshot().unwrap();
        assert_eq!(budget.outstanding, 1);
        assert!(!budget.recovery_pending);

        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_eq!(origin.calls(), [StoreOperation::Load]);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(5)))
        );
        let publish = broker.read_publish().await.unwrap();
        assert!(publish.dup);
        assert_eq!(publish.pkid, 5);
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
async fn assert_shutdown_publish_failure(
    driver: &mut EventLoop,
    notice: DisconnectNotice,
    expected: PublishNoticeError,
) {
    assert_matches!(
        driver.poll().await,
        Err(ConnectionError::OrderedDisconnect(DisconnectNoticeError::Publish(error))) if error == expected
    );
    assert_matches!(
        notice.wait_async().await,
        Err(DisconnectNoticeError::Publish(error)) if error == expected
    );
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn fresh_session_records_replay_loss_before_ordered_shutdown() {
    for checkpoint in [
        persisted_qos1_session("ordered"),
        checkpoint_with_surviving_publish("ordered"),
    ] {
        let (_, options, mut peers) = replay_options(checkpoint);
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (event, _broker) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::Accept { session_saved: false })
            );
            assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(ack))) if !ack.session_present);
            let notice = client.try_disconnect_after_queued().unwrap();
            assert_shutdown_publish_failure(&mut driver, notice, PublishNoticeError::SessionReset).await;
        }).await.unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn retry_records_missing_replay_before_shutdown_admitted_during_connect() {
    for partial in [false, true] {
        let mut initial = checkpoint_with_surviving_publish("ordered");
        initial
            .replay
            .extend(persisted_qos1_session_with_pkid("ordered", 2).replay);
        let (store, mut options, mut peers) = replay_options(initial);
        options.set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            tokio::select! {
                event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
                _broker = peers.connect(ConnectBehavior::StallAfterConnect) => {}
            }
            store.state.lock().unwrap().session = partial.then(|| persisted_qos1_session("ordered"));
            let (event, (notice, _broker)) = tokio::join!(driver.poll(), async {
                // The replacement checkpoint has already been loaded.
                let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
                let notice = client.try_disconnect_after_queued().unwrap();
                broker.framed.connack(ConnAck {
                    code: ConnectReturnCode::Success,
                    session_present: true,
                    properties: None,
                }).await.unwrap();
                (notice, broker)
            });
            assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
            if partial {
                assert_matches!(driver.poll().await, Ok(Event::Outgoing(Outgoing::Publish(1))));
            }
            assert_shutdown_publish_failure(&mut driver, notice, PublishNoticeError::SessionReset).await;
        }).await.unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn ordered_shutdown_accepts_origin_replay_completed_after_redirect_rollback() {
    let mut release = persisted_qos1_session("redirect");
    release.replay = vec![PersistedRequest::PubRel(PersistedPubRel { pkid: 1 })];
    let mut with_properties = persisted_qos1_session("redirect");
    let publish = checkpoint_publish_mut(&mut with_properties, 0);
    publish.dup = false;
    publish.properties = Some(PersistedPublishProperties {
        correlation_data: Some(vec![1, 2, 3]),
        user_properties: vec![("source".into(), "origin".into())],
        ..publish_properties_with_format(0)
    });
    for expiry in [Some(PERSISTENT_SESSION_EXPIRY), Some(0), None] {
        for checkpoint in [
            persisted_qos1_session("redirect"),
            checkpoint_with_surviving_publish("redirect"),
            with_properties.clone(),
            release.clone(),
        ] {
            let (_, mut options, mut peers) = replay_options(checkpoint);
            options.set_session_expiry_interval(expiry);
            redirect_to_checkpoint(&mut options, Arc::new(FaultSessionStore::new(None)));
            let (client, mut driver) = AsyncClient::builder(options).build();
            time::timeout(TEST_TIMEOUT, async {
                let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
                assert_matches!(result, Ok(Event::Redirect(_)));
                let mut broker = peers.refuse_target_and_resume_origin(&mut driver).await;
                match driver.poll().await.unwrap() {
                    Event::Outgoing(Outgoing::Publish(1)) => {
                        let publish = broker.read_publish().await.unwrap();
                        assert!(publish.dup);
                        broker.ack(publish.pkid).await;
                        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
                    }
                    Event::Outgoing(Outgoing::PubRel(1)) => {
                        assert_matches!(broker.read_packet().await, Some(Packet::PubRel(rel)) if rel.pkid == 1);
                        broker.pubcomp(1).await;
                        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubComp(_))));
                    }
                    event => panic!("unexpected replay event: {event:?}"),
                }
                let notice = client.try_disconnect_after_queued().unwrap();
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Disconnect))
                );
                notice.wait_async().await.unwrap();
            })
            .await
            .unwrap();
        }
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn redirect_rollback_requires_the_zero_expiry_origin_to_reload_its_publish() {
    let mut changed = persisted_qos1_session("redirect");
    checkpoint_publish_mut(&mut changed, 0).topic = b"replacement".to_vec();
    for replacement in [None, Some(changed)] {
        let (store, mut options, mut peers) = replay_options(persisted_qos1_session("redirect"));
        options
            .set_session_expiry_interval(Some(0))
            .set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        redirect_to_checkpoint(&mut options, Arc::new(FaultSessionStore::new(None)));
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
            assert_matches!(result, Ok(Event::Redirect(_)));
            let replaced = replacement.is_some();
            store.state.lock().unwrap().session = replacement;
            let _broker = peers.refuse_target_and_resume_origin(&mut driver).await;
            assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
            if replaced {
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Publish(1)))
                );
            }
            let notice = client.try_disconnect_after_queued().unwrap();
            assert_shutdown_publish_failure(&mut driver, notice, PublishNoticeError::SessionReset)
                .await;
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn ordered_shutdown_rejects_origin_replay_left_behind_on_redirect() {
    for reason in [
        RedirectReason::UseAnotherServer,
        RedirectReason::ServerMoved,
    ] {
        let (_, mut options, mut peers) = replay_options(persisted_qos1_session("redirect"));
        redirect_to_checkpoint(&mut options, Arc::new(FaultSessionStore::new(None)));
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (result, _origin) = tokio::join!(driver.poll(), peers.redirect_with_reason(reason));
            assert_matches!(result, Ok(Event::Redirect(_)));
            let (event, _target) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::Accept {
                    session_saved: false
                })
            );
            assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(_))));
            let notice = client.try_disconnect_after_queued().unwrap();
            assert_shutdown_publish_failure(&mut driver, notice, PublishNoticeError::Redirected)
                .await;
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn redirect_rollback_only_preserves_exchanges_in_the_origin_checkpoint() {
    for transmitted in [false, true] {
        let (store, mut options, mut peers) = replay_options(persisted_qos1_session("redirect"));
        store.state.lock().unwrap().session = None;
        redirect_to_checkpoint(&mut options, Arc::new(FaultSessionStore::new(None)));
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (event, mut origin) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::Accept {
                    session_saved: false
                })
            );
            assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(_))));
            let publish = client
                .try_publish_tracked("origin", "payload", PublishOptions::at_least_once())
                .unwrap();
            if transmitted {
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Publish(1)))
                );
                origin.read_publish().await.unwrap();
            }
            driver.clean();
            let (event, _origin) = tokio::join!(driver.poll(), peers.redirect());
            assert_matches!(event, Ok(Event::Redirect(_)));
            assert_matches!(
                publish.wait_async().await,
                Err(PublishNoticeError::Redirected)
            );
            let mut broker = peers.refuse_target_and_resume_origin(&mut driver).await;
            let notice = client.try_disconnect_after_queued().unwrap();
            if transmitted {
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Publish(1)))
                );
                let replay = broker.read_publish().await.unwrap();
                broker.ack(replay.pkid).await;
                assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
                assert_matches!(
                    driver.poll().await,
                    Ok(Event::Outgoing(Outgoing::Disconnect))
                );
                notice.wait_async().await.unwrap();
            } else {
                assert_shutdown_publish_failure(
                    &mut driver,
                    notice,
                    PublishNoticeError::Redirected,
                )
                .await;
            }
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
async fn cancel_connect_with_ordered_shutdown(
    client: &AsyncClient,
    driver: &mut EventLoop,
    peers: &mut ReplayPeers,
) -> DisconnectNotice {
    tokio::select! {
        event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
        _broker = peers.connect(ConnectBehavior::StallAfterConnect) => {
            client.try_disconnect_after_queued().unwrap()
        }
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn filtered_replay_identity_change_fails_ordered_shutdown_after_cancelled_connect() {
    for change_store in [false, true] {
        let (store, options, mut peers) =
            replay_options(checkpoint_with_surviving_publish("ordered"));
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let notice =
                cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
            // Without clean(), the fence is still in the channel and replay was never installed.
            assert!(driver.pending_is_empty());
            if change_store {
                driver
                    .options
                    .set_session_store(MemorySessionStore::new(None));
            } else {
                driver.options.set_client_id("replacement".into());
            }
            assert_matches!(
                driver.poll().await,
                Err(ConnectionError::OrderedDisconnect(
                    DisconnectNoticeError::SessionReset
                ))
            );
            assert_matches!(
                notice.wait_async().await,
                Err(DisconnectNoticeError::SessionReset)
            );
            assert_eq!(store.calls(), [StoreOperation::Load]);
            assert!(peers.0.is_empty());
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn same_key_store_replacement_records_publish_failures_before_ordered_shutdown() {
    for (clean, tracked) in [(false, false), (false, true), (true, true)] {
        let (store, options, mut peers) = replay_options(persisted_qos1_session("ordered"));
        store.state.lock().unwrap().session = None;
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let publish = if tracked {
                Some(
                    client
                        .try_publish_tracked("old", "queued", PublishOptions::at_least_once())
                        .unwrap(),
                )
            } else {
                client
                    .try_publish("old", "queued", PublishOptions::at_least_once())
                    .unwrap();
                None
            };
            tokio::select! {
                event = driver.poll() => panic!("unexpected event during CONNECT: {event:?}"),
                _broker = peers.connect(ConnectBehavior::StallAfterConnect) => {}
            }
            if clean {
                driver.clean();
            }
            driver
                .options
                .set_session_store(MemorySessionStore::new(None));
            let (result, _broker) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::Accept {
                    session_saved: false
                })
            );
            assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(_))));
            if let Some(notice) = publish {
                assert_matches!(
                    notice.wait_async().await,
                    Err(PublishNoticeError::SessionReset)
                );
            }
            let fence = client.try_disconnect_after_queued().unwrap();
            assert_shutdown_publish_failure(&mut driver, fence, PublishNoticeError::SessionReset)
                .await;
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn lost_or_replaced_replay_after_cancelled_connect_fails_ordered_shutdown() {
    let mut empty = persisted_qos1_session("ordered");
    empty.replay.clear();
    let invalid = checkpoint_with_invalid_publish("ordered", 7, PersistedQoS::AtLeastOnce);
    let partial = persisted_qos1_session("ordered");
    let mut replaced = partial.clone();
    replaced
        .replay
        .extend(persisted_qos1_session_with_pkid("ordered", 3).replay);
    let mut reused = partial.clone();
    reused
        .replay
        .push(PersistedRequest::Unsubscribe(PersistedUnsubscribe {
            pkid: u16::MAX,
            filters: vec!["topic".into()],
            properties: None,
        }));
    let mut initial = checkpoint_with_surviving_publish("ordered");
    initial
        .replay
        .extend(persisted_qos1_session_with_pkid("ordered", 2).replay);
    let mut releasing = checkpoint_with_surviving_publish("ordered");
    releasing
        .replay
        .push(PersistedRequest::PubRel(PersistedPubRel { pkid: u16::MAX }));
    let qos1 = checkpoint_with_surviving_publish("ordered");
    let mut qos2 = qos1.clone();
    checkpoint_publish_mut(&mut qos2, 1).qos = PersistedQoS::ExactlyOnce;
    let mut pubrel = qos1.clone();
    pubrel.replay[1] = PersistedRequest::PubRel(PersistedPubRel { pkid: 1 });
    let mut changed = persisted_qos1_session("ordered");
    checkpoint_publish_mut(&mut changed, 0).payload[0] ^= 1;
    let mut properties = persisted_qos1_session("ordered");
    checkpoint_publish_mut(&mut properties, 0).properties = Some(publish_properties_with_format(0));
    for (original, replacement) in [
        (&qos1, Some(changed)),
        (&qos1, Some(properties)),
        (&qos1, Some(qos2.clone())),
        (&qos1, Some(pubrel.clone())),
        (&qos2, Some(qos1.clone())),
        (&pubrel, Some(qos2.clone())),
        (&initial, None),
        (&initial, Some(empty)),
        (&initial, Some(invalid)),
        (&initial, Some(partial)),
        (&initial, Some(replaced)),
        (&releasing, Some(reused)),
    ] {
        let (store, mut options, mut peers) = replay_options(original.clone());
        options.set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let notice =
                cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
            store.state.lock().unwrap().session = replacement;
            assert_matches!(
                driver.poll().await,
                Err(ConnectionError::OrderedDisconnect(
                    DisconnectNoticeError::SessionReset
                ))
            );
            assert_matches!(
                notice.wait_async().await,
                Err(DisconnectNoticeError::SessionReset)
            );
            assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
            assert!(peers.0.is_empty());
        })
        .await
        .unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn filtered_replay_can_advance_to_pubrel_across_cancelled_connect() {
    let mut original = checkpoint_with_surviving_publish("ordered");
    checkpoint_publish_mut(&mut original, 1).qos = PersistedQoS::ExactlyOnce;
    let (store, options, mut peers) = replay_options(original);
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let notice = cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
        let mut replacement = persisted_qos1_session("ordered");
        replacement.replay[0] = PersistedRequest::PubRel(PersistedPubRel { pkid: 1 });
        store.state.lock().unwrap().session = Some(replacement);
        let (event, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(event, Ok(Event::Incoming(Packet::ConnAck(_))));
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::PubRel(1)))
        );
        assert_matches!(broker.read_packet().await, Some(Packet::PubRel(rel)) if rel.pkid == 1);
        broker.pubcomp(1).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubComp(_))));
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Disconnect))
        );
        notice.wait_async().await.unwrap();
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn filtered_replay_with_no_survivors_allows_broker_only_ordered_shutdown() {
    let checkpoint = checkpoint_with_invalid_publish("ordered", 7, PersistedQoS::AtLeastOnce);
    let (store, mut options, mut peers) = replay_options(checkpoint);
    options.set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let notice = cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
        store.state.lock().unwrap().session = None;
        let (result, _broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert!(driver.diagnostics().session.broker_only_session_resume);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Disconnect))
        );
        notice.wait_async().await.unwrap();
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
        assert!(store.current().is_none());
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn same_key_store_replacement_fails_ordered_shutdown_for_a_channel_publish() {
    let (store, options, mut peers) = replay_options(persisted_qos1_session("ordered"));
    store.state.lock().unwrap().session = None;
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let publish = client
            .try_publish_tracked("original/only", "queued", PublishOptions::at_least_once())
            .unwrap();
        let notice = cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
        driver
            .options
            .set_session_store(MemorySessionStore::new(None));
        assert_matches!(
            driver.poll().await,
            Err(ConnectionError::OrderedDisconnect(
                DisconnectNoticeError::SessionReset
            ))
        );
        assert_matches!(
            notice.wait_async().await,
            Err(DisconnectNoticeError::SessionReset)
        );
        assert_matches!(
            publish.wait_async().await,
            Err(PublishNoticeError::SessionReset)
        );
        assert!(peers.0.is_empty());
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn filtered_replay_with_no_survivors_allows_ordered_shutdown_after_store_change() {
    let checkpoint = checkpoint_with_invalid_publish("ordered", 7, PersistedQoS::AtLeastOnce);
    let (store, options, mut peers) = replay_options(checkpoint);
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let notice = cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
        driver
            .options
            .set_session_store(MemorySessionStore::new(None));
        let (result, _broker) = tokio::join!(
            driver.poll(),
            peers.connect(ConnectBehavior::Accept {
                session_saved: false
            })
        );
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(_))));
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Disconnect))
        );
        notice.wait_async().await.unwrap();
        assert_eq!(store.calls(), [StoreOperation::Load]);
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn filtered_replay_precedes_ordered_shutdown_after_cancelled_connect() {
    for clean in [false, true] {
        check_ordered_shutdown_after_cancelled_connect(clean).await;
    }
}

#[cfg(feature = "ordered-shutdown")]
async fn check_ordered_shutdown_after_cancelled_connect(clean: bool) {
    let (store, options, mut peers) = replay_options(checkpoint_with_surviving_publish("ordered"));
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let notice = cancel_connect_with_ordered_shutdown(&client, &mut driver, &mut peers).await;
        if clean {
            driver.clean();
        }
        assert_eq!(driver.pending_len(), usize::from(clean));
        let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Publish(1)))
        );
        let publish = broker.read_publish().await.unwrap();
        assert!(publish.dup);
        assert_eq!(publish.pkid, 1);
        assert_eq!(store.current().unwrap().replay.len(), 1);

        // The fence must observe completion of the restored QoS 1 exchange.
        assert!(
            time::timeout(Duration::from_millis(50), driver.poll())
                .await
                .is_err()
        );
        broker.ack(1).await;
        assert_matches!(driver.poll().await, Ok(Event::Incoming(Packet::PubAck(_))));
        assert_matches!(
            driver.poll().await,
            Ok(Event::Outgoing(Outgoing::Disconnect))
        );
        notice.wait_async().await.unwrap();
        assert!(!driver.diagnostics().connected);
        assert!(store.current().unwrap().replay.is_empty());
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn shutdown_timeout_clears_only_a_confirmed_zero_expiry_session() {
    for (filtered, expiry) in [
        (false, None),
        (true, None),
        (true, Some(300)),
        (true, Some(0)),
    ] {
        let checkpoint = if filtered {
            checkpoint_with_surviving_publish("expiry")
        } else {
            persisted_qos1_session("expiry")
        };
        let (store, mut options, mut peers) = replay_options(checkpoint);
        let behavior = if let Some(expiry) = expiry {
            ConnectBehavior::AcceptExplicit {
                session_present: true,
                session_expiry_interval: Some(expiry),
            }
        } else {
            options.set_session_expiry_interval(Some(0));
            ConnectBehavior::StallAfterConnect
        };
        store.state.lock().unwrap().save_release = Some(Arc::new(tokio::sync::Notify::new()));
        let (client, mut driver) = AsyncClient::builder(options).build();
        // Expire the fence only after the attempt has reached the intended await.
        let mut attempt = Box::pin(driver.poll());
        let _broker = tokio::select! {
            event = &mut attempt => panic!("unexpected event during CONNECT: {event:?}"),
            broker = peers.connect(behavior) => broker,
        };
        assert!(futures_util::FutureExt::now_or_never(attempt.as_mut()).is_none());
        let notice = client
            .try_disconnect_after_queued_with_timeout(Duration::ZERO)
            .unwrap();
        let event = time::timeout(TEST_TIMEOUT, attempt).await.unwrap();
        assert_matches!(
            event,
            Err(ConnectionError::OrderedDisconnect(
                DisconnectNoticeError::DisconnectTimeout
            ))
        );
        assert_matches!(
            notice.wait_async().await,
            Err(DisconnectNoticeError::DisconnectTimeout)
        );
        assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
        let mut expected = vec![StoreOperation::Load];
        if expiry.is_some() {
            expected.push(StoreOperation::Save);
        }
        let clear = expiry == Some(0);
        if clear {
            expected.push(StoreOperation::Clear);
        }
        assert_eq!(store.calls(), expected);
        assert_eq!(store.current().is_none(), clear);
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn terminal_redirect_failure_clears_the_expired_target_only() {
    for (expiry, defer_clear, fail_clear) in [
        (60, false, false),
        (0, false, false),
        (0, true, false),
        (0, false, true),
    ] {
        let original = persisted_qos1_session("redirect");
        let (origin, mut options, mut peers) = replay_options(original.clone());
        let target = Arc::new(FaultSessionStore::new(Some(
            checkpoint_with_surviving_publish("redirect"),
        )));
        target.fail_next(StoreOperation::Save);
        target.state.lock().unwrap().defer_clear = defer_clear;
        if fail_clear {
            target.fail_next(StoreOperation::Clear);
        }
        redirect_to_checkpoint(&mut options, target.clone());
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
            assert_matches!(result, Ok(Event::Redirect(_)));
            let (result, (notice, _target)) = tokio::join!(driver.poll(), async {
                let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
                let notice = client.try_disconnect_after_queued().unwrap();
                broker
                    .framed
                    .raw_connack(&[0x20, 8, 1, 0, 5, 0x11, 0, 0, 0, expiry])
                    .await
                    .unwrap();
                (notice, broker)
            });
            assert_matches!(result, Err(ConnectionError::OrderedDisconnect(
                DisconnectNoticeError::Transport(error)))
                if matches!(error.as_ref(), ConnectionError::Redirect(redirect)
                    if matches!(&redirect.failure, RedirectFailure::FollowFailed(source)
                        if matches!(source.as_ref(), ConnectionError::SessionStore(_)))));
            assert_matches!(
                notice.wait_async().await,
                Err(DisconnectNoticeError::Transport(_))
            );
            assert_eq!(driver.options.session_store_scope(), "origin");
            if fail_clear {
                assert_matches!(driver.poll().await, Err(ConnectionError::SessionStore(_)));
            }
            assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
            assert_eq!(origin.calls(), [StoreOperation::Load]);
            assert_eq!(origin.current(), Some(original));
            assert_eq!(target.current().is_none(), expiry == 0 && !fail_clear);
            let mut expected = vec![StoreOperation::Load, StoreOperation::Save];
            if expiry == 0 {
                expected.push(StoreOperation::Clear);
            }
            assert_eq!(target.calls(), expected);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn failed_qos2_reconciliation_expires_replay_only_at_zero_expiry() {
    for filtered in [false, true] {
        for expiry in [60, 0] {
            let mut session = if filtered {
                checkpoint_with_surviving_publish("expired")
            } else {
                persisted_qos1_session("expired")
            };
            checkpoint_publish_mut(&mut session, usize::from(filtered)).qos =
                PersistedQoS::ExactlyOnce;
            let (store, options, mut peers) = replay_options(session);
            let builder = AsyncClient::builder(options);
            #[cfg(feature = "bounded-publish")]
            let builder = builder.publish_budget(PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 1024,
            });
            let (_client, mut driver) = builder.build();
            time::timeout(TEST_TIMEOUT, async {
                let (result, _broker) = tokio::join!(driver.poll(), async {
                    let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
                    // Session Present, negotiated expiry, Maximum QoS 1.
                    broker
                        .framed
                        .raw_connack(&[0x20, 10, 1, 0, 7, 0x11, 0, 0, 0, expiry, 0x24, 1])
                        .await
                        .unwrap();
                    broker
                });
                assert_matches!(
                    result,
                    Err(ConnectionError::MqttState(
                        StateError::QoSNotSupported { .. }
                    ))
                );
                assert_eq!(driver.pending_len(), usize::from(expiry != 0));
                assert_eq!(
                    driver.diagnostics().outbound.packet_identifiers_in_use,
                    usize::from(expiry != 0)
                );
                #[cfg(feature = "bounded-publish")]
                assert_eq!(
                    _client.publish_budget_snapshot().unwrap().outstanding,
                    usize::from(expiry != 0)
                );
                assert_eq!(store.current().is_none(), expiry == 0);
                let (retry, mut broker) = tokio::join!(driver.poll(), peers.resume());
                if expiry == 0 {
                    assert_matches!(retry, Err(ConnectionError::SessionStateMismatch { .. }));
                    assert!(driver.pending_is_empty());
                } else {
                    assert_matches!(retry, Ok(Event::Incoming(Packet::ConnAck(_))));
                    assert_matches!(
                        driver.poll().await,
                        Ok(Event::Outgoing(Outgoing::Publish(1)))
                    );
                    assert_eq!(broker.read_publish().await.unwrap().pkid, 1);
                }
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn failed_or_cancelled_connack_verification_expires_filtered_replay() {
    #[derive(Debug)]
    struct Authority {
        cancel: bool,
        verifying: tokio::sync::Notify,
        failures: std::sync::atomic::AtomicUsize,
    }
    impl AsyncAuthenticator for Authority {
        fn respond(&self, _: AsyncAuthContext, challenge: AsyncAuthChallenge) -> AuthFuture {
            if matches!(challenge, AsyncAuthChallenge::Success { .. }) {
                self.verifying.notify_one();
                if self.cancel {
                    return Box::pin(std::future::pending());
                }
                return Box::pin(async { Err(AuthError::Failed("rejected".into())) });
            }
            Box::pin(async { Ok(AuthAction::Complete) })
        }
        fn failure(&self, _: AsyncAuthContext, _: AuthError) {
            self.failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    for cancel in [false, true] {
        let (store, mut options, mut peers) =
            replay_options(checkpoint_with_surviving_publish("auth"));
        let authority = Arc::new(Authority {
            cancel,
            verifying: tokio::sync::Notify::new(),
            failures: std::sync::atomic::AtomicUsize::new(0),
        });
        options
            .set_authentication_method(Some("test".into()))
            .set_async_authenticator(authority.clone());
        let (_client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let (result, _broker) = tokio::join!(async {
                if cancel {
                    tokio::select! {
                        event = driver.poll() => panic!("unexpected event during verification: {event:?}"),
                        () = authority.verifying.notified() => None,
                    }
                } else {
                    Some(driver.poll().await)
                }
            }, async {
                let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
                broker.framed.raw_connack(b"\x20\x0f\x01\x00\x0c\x11\x00\x00\x00\x00\x15\x00\x04test").await.unwrap();
                broker
            });
            if !cancel {
                assert_matches!(result, Some(Err(ConnectionError::MqttState(StateError::AuthError(_)))));
            }
            assert_eq!(authority.failures.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert!(driver.pending_is_empty());
            assert_eq!(driver.diagnostics().outbound.packet_identifiers_in_use, 0);
            assert!(!driver.diagnostics().connected);
            if cancel {
                assert!(driver.diagnostics().session.session_store_clear_pending);
                // Cleanup must still target the previous store after an option change.
                driver.options.clear_session_store();
                let (_event, _peer) = tokio::join!(
                    driver.poll(),
                    peers.connect(ConnectBehavior::Accept { session_saved: false })
                );
            }
            assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Save, StoreOperation::Clear]);
            assert!(store.current().is_none());
        }).await.unwrap();
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn terminal_filtered_save_failure_clears_only_zero_expiry_sessions() {
    for (expiry, defer_clear, fail_clear) in [
        (300, false, false),
        (0, false, false),
        (0, true, false),
        (0, false, true),
    ] {
        let (store, options, mut peers) =
            replay_options(checkpoint_with_surviving_publish("expiry"));
        store.fail_next(StoreOperation::Save);
        store.state.lock().unwrap().defer_clear = defer_clear;
        if fail_clear {
            store.fail_next(StoreOperation::Clear);
        }
        let (client, mut driver) = AsyncClient::builder(options).build();
        time::timeout(TEST_TIMEOUT, async {
            let notice = client.try_disconnect_after_queued().unwrap();
            let (result, _broker) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::AcceptExplicit {
                    session_present: true,
                    session_expiry_interval: Some(expiry),
                })
            );
            assert_matches!(
                result,
                Err(ConnectionError::OrderedDisconnect(DisconnectNoticeError::Persistence(error)))
                    if error.to_string().contains("injected Save failure")
            );
            assert_matches!(
                notice.wait_async().await,
                Err(DisconnectNoticeError::Persistence(_))
            );
            if expiry == 0 {
                assert_eq!(
                    store.calls(),
                    [
                        StoreOperation::Load,
                        StoreOperation::Save,
                        StoreOperation::Clear
                    ]
                );
            } else {
                assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Save]);
            }
            assert_eq!(
                store.current().is_none(),
                expiry == 0 && !defer_clear && !fail_clear
            );
            if fail_clear {
                assert_matches!(driver.poll().await, Err(ConnectionError::SessionStore(error))
                    if error.to_string().contains("injected Clear failure"));
            }
            assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
            assert_eq!(store.current().is_none(), expiry == 0 && !fail_clear);
            assert_eq!(
                driver.diagnostics().session.session_store_clear_pending,
                fail_clear
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn filtered_checkpoint_records_the_negotiated_expiry_before_replay() {
    for expiry in [Some(300), Some(0), None] {
        let (store, mut options, mut peers) =
            replay_options(checkpoint_with_surviving_publish("expiry"));
        options.set_session_expiry_interval(Some(120));
        let (_client, mut driver) = AsyncClient::builder(options).build();
        let (result, _broker) = time::timeout(TEST_TIMEOUT, async {
            tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::AcceptExplicit {
                    session_present: true,
                    session_expiry_interval: expiry
                })
            )
        })
        .await
        .unwrap();
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(_))));
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Save]);
        assert!(!driver.diagnostics().session.session_store_clear_pending);
        let saved = store.current().unwrap();
        assert_eq!(saved.session_expiry_interval, expiry.or(Some(120)));
        assert_eq!(saved.replay.len(), 1);
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn fresh_session_closes_before_a_cancelled_terminal_clear() {
    let (store, options, mut peers) = replay_options(persisted_qos1_session("ordered"));
    store.state.lock().unwrap().defer_clear = true;
    let (client, mut driver) = AsyncClient::builder(options).build();
    time::timeout(TEST_TIMEOUT, async {
        let notice = client.try_disconnect_after_queued().unwrap();
        let mut attempt = Box::pin(driver.poll());
        let mut broker = tokio::select! {
            event = &mut attempt => panic!("unexpected event during CONNECT: {event:?}"),
            broker = peers.connect(ConnectBehavior::Accept { session_saved: false }) => broker,
        };
        assert!(futures_util::FutureExt::now_or_never(attempt.as_mut()).is_none());
        assert_matches!(
            notice.wait_async().await,
            Err(DisconnectNoticeError::SessionReset)
        );
        let error = broker.framed.readb(&mut VecDeque::new()).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        assert!(store.current().is_some());
        drop(attempt);
        assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Clear]);
        assert!(store.current().is_none());
    })
    .await
    .unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn fresh_session_fails_ordered_shutdown_only_if_filtered_replay_had_surviving_work() {
    for has_survivor in [true, false] {
        let checkpoint = if has_survivor {
            checkpoint_with_surviving_publish("ordered")
        } else {
            checkpoint_with_invalid_publish("ordered", 7, PersistedQoS::AtLeastOnce)
        };
        let (store, options, mut peers) = replay_options(checkpoint);
        let (client, mut driver) = AsyncClient::builder(options).build();
        let (result, (notice, mut broker)) = time::timeout(TEST_TIMEOUT, async {
            tokio::join!(driver.poll(), async {
                let mut broker = peers.connect(ConnectBehavior::StallAfterConnect).await;
                let notice = client.try_disconnect_after_queued().unwrap();
                broker
                    .framed
                    .connack(ConnAck {
                        code: ConnectReturnCode::Success,
                        session_present: false,
                        properties: None,
                    })
                    .await
                    .unwrap();
                (notice, broker)
            })
        })
        .await
        .unwrap();
        assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if !ack.session_present);
        assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Clear]);
        assert!(driver.pending_is_empty());
        if has_survivor {
            assert_matches!(
                time::timeout(SETUP_TIMEOUT, notice.wait_async())
                    .await
                    .unwrap(),
                Err(DisconnectNoticeError::SessionReset)
            );
            assert!(!driver.diagnostics().connected);
            assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
            let closed = time::timeout(SETUP_TIMEOUT, broker.framed.readb(&mut VecDeque::new()))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(closed.kind(), ErrorKind::ConnectionAborted);
        } else {
            assert_matches!(
                time::timeout(TEST_TIMEOUT, driver.poll()).await.unwrap(),
                Ok(Event::Outgoing(Outgoing::Disconnect))
            );
            time::timeout(SETUP_TIMEOUT, notice.wait_async())
                .await
                .unwrap()
                .unwrap();
        }
    }
}

#[cfg(feature = "bounded-publish")]
#[tokio::test]
async fn failed_redirect_keeps_publish_admission_closed_until_filtered_origin_reloads() {
    for reuse_session in [false, true] {
        let (store, mut options, mut peers) =
            replay_options(checkpoint_with_surviving_publish("redirect"));
        options
            .set_session_store_scope("origin")
            .set_redirect_policy(RedirectPolicy::new(
                std::num::NonZeroUsize::new(1).unwrap(),
                move |context| {
                    let mut profile = RedirectTargetProfile::isolated(
                        context.references[0].clone(),
                        Transport::tcp(),
                    )
                    .unwrap();
                    if reuse_session {
                        profile = profile.client_id(RedirectClientId::Reuse).session(
                            RedirectSession::Reuse {
                                store_scope: "origin".into(),
                            },
                        );
                    }
                    RedirectDecision::follow(profile)
                },
            ));
        let (client, mut driver) = AsyncClient::builder(options)
            .publish_budget(PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 1024,
            })
            .build();

        time::timeout(TEST_TIMEOUT, async {
            let (result, _origin) = tokio::join!(driver.poll(), peers.redirect());
            assert_matches!(result, Ok(Event::Redirect(_)));
            let (result, _target) = tokio::join!(
                driver.poll(),
                peers.connect(ConnectBehavior::RefuseBadUserNamePassword)
            );
            assert_matches!(result, Err(ConnectionError::Redirect(_)));
            // A target sharing the origin's store also loads the provisional session.
            let mut calls = vec![StoreOperation::Load];
            if reuse_session {
                calls.push(StoreOperation::Load);
            }
            assert_eq!(store.calls(), calls);
            assert_matches!(
                client.try_publish("new", "new", PublishOptions::at_least_once()),
                Err(ClientError::PublishBudget {
                    reason: PublishBudgetError::RecoveryPending,
                    ..
                })
            );
            let (result, mut broker) = tokio::join!(driver.poll(), peers.resume());
            assert_matches!(result, Ok(Event::Incoming(Packet::ConnAck(ack))) if ack.session_present);
            calls.extend([StoreOperation::Load, StoreOperation::Save]);
            assert_eq!(store.calls(), calls);
            let budget = client.publish_budget_snapshot().unwrap();
            assert!(!budget.recovery_pending);
            assert_eq!(budget.outstanding, 1);
            assert_matches!(
                driver.poll().await,
                Ok(Event::Outgoing(Outgoing::Publish(1)))
            );
            let publish = broker.read_publish().await.unwrap();
            assert!(publish.dup);
            assert_eq!(publish.pkid, 1);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn fresh_session_clears_a_filtered_checkpoint_without_saving_or_replaying_it() {
    let (listener, port) = reserve_listener().await;
    let store = FaultSessionStore::new(Some(checkpoint_with_surviving_publish("expired-replay")));
    store.fail_next(StoreOperation::Save);
    let mut options = MqttOptions::new("expired-replay", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());
    let builder = AsyncClient::builder(options);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        max_bytes: 1024,
    });
    let (client, mut eventloop) = builder.build();
    #[cfg(not(feature = "bounded-publish"))]
    let _client = client;

    let broker = task::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        TestBroker::from_socket(socket, ConnectBehavior::RefuseBadUserNamePassword).await;
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await
    });
    // A refusal cannot establish whether the old session still exists.
    assert_matches!(
        time::timeout(TEST_TIMEOUT, eventloop.poll()).await.unwrap(),
        Err(ConnectionError::ConnectionRefused(
            ConnectReturnCode::BadUserNamePassword
        ))
    );
    assert_eq!(store.calls(), [StoreOperation::Load]);
    assert!(!eventloop.diagnostics().session.session_store_loaded);
    assert!(eventloop.pending_is_empty());
    #[cfg(feature = "bounded-publish")]
    {
        let budget = client.publish_budget_snapshot().unwrap();
        assert!(budget.recovery_pending);
        assert_eq!((budget.outstanding, budget.retained_bytes), (0, 0));
    }

    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(event, Event::Incoming(Packet::ConnAck(ack)) if !ack.session_present);
    let _broker = broker.await.unwrap();
    assert_eq!(
        store.calls(),
        [
            StoreOperation::Load,
            StoreOperation::Load,
            StoreOperation::Clear
        ]
    );
    assert!(store.current().is_none());
    assert!(eventloop.pending_is_empty());
    assert_eq!(
        eventloop.diagnostics().outbound.packet_identifiers_in_use,
        0
    );
    #[cfg(feature = "bounded-publish")]
    {
        let budget = client.publish_budget_snapshot().unwrap();
        assert!(!budget.recovery_pending);
        assert_eq!((budget.outstanding, budget.retained_bytes), (0, 0));
    }
}

#[tokio::test]
async fn invalid_restored_qos1_and_control_requests_are_removed_before_resuming() {
    let (listener, port) = reserve_listener().await;
    let mut checkpoint =
        checkpoint_with_invalid_publish("invalid-replay", 7, PersistedQoS::AtLeastOnce);
    checkpoint.replay.extend([
        PersistedRequest::Subscribe(PersistedSubscribe {
            pkid: 10,
            filters: vec![PersistedFilter {
                path: "sensor/+".into(),
                qos: PersistedQoS::AtLeastOnce,
                nolocal: false,
                preserve_retain: false,
                retain_forward_rule: PersistedRetainForwardRule::OnEverySubscribe,
            }],
            properties: Some(PersistedSubscribeProperties {
                id: Some(0),
                user_properties: vec![],
            }),
        }),
        PersistedRequest::Unsubscribe(PersistedUnsubscribe {
            pkid: 11,
            filters: vec!["sensor/+".into()],
            properties: Some(PersistedUnsubscribeProperties {
                user_properties: vec![("key".into(), "invalid\0value".into())],
            }),
        }),
        PersistedRequest::Unsubscribe(PersistedUnsubscribe {
            pkid: 12,
            filters: vec!["$share//sensor".into()],
            properties: None,
        }),
    ]);
    let surviving = persisted_qos1_session_with_pkid("invalid-replay", 9);
    checkpoint.replay.extend(surviving.replay.clone());
    let store = FaultSessionStore::new(Some(checkpoint.clone()));
    store.fail_next(StoreOperation::Save);

    let mut options = MqttOptions::new("invalid-replay", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());
    let builder = AsyncClient::builder(options).capacity(4);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 1,
        max_bytes: 1024,
    });
    let (_client, mut eventloop) = builder.build();

    time::timeout(TEST_TIMEOUT, async {
        let broker = task::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut first = TestBroker::from_socket(socket, ConnectBehavior::Accept { session_saved: true }).await;
            assert!(first.read_packet().await.is_none(), "failed save must block replay");
            let mut broker = TestBroker::from_listener(listener, ConnectBehavior::Accept { session_saved: true }).await;
            broker.read_publish().await.unwrap()
        });
        assert_matches!(eventloop.poll().await, Err(ConnectionError::SessionStore(_)));
        assert_eq!(store.current(), Some(checkpoint));
        assert_eq!(store.calls(), vec![StoreOperation::Load, StoreOperation::Save]);
        assert!(eventloop.pending_is_empty());
        assert_eq!(eventloop.diagnostics().outbound.packet_identifiers_in_use, 0);

        assert_matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::ConnAck(ack)) if ack.session_present);
        assert_eq!(eventloop.pending_len(), 1);
        assert_eq!(eventloop.diagnostics().outbound.packet_identifiers_in_use, 1);
        assert_eq!(store.current(), Some(surviving));

        assert_matches!(eventloop.poll().await.unwrap(), Event::Outgoing(Outgoing::Publish(9)));
        let publish = broker.await.unwrap();
        assert_eq!(publish.pkid, 9);
        assert!(publish.dup);
    }).await.unwrap();
}

#[tokio::test]
async fn invalid_qos2_replay_preserves_the_checkpoint_until_a_fresh_session() {
    for (policy, reset) in [
        (BrokerSessionResumePolicy::Strict, false),
        (BrokerSessionResumePolicy::AllowBrokerOnly, false),
        (BrokerSessionResumePolicy::Strict, true),
    ] {
        let (listener, port) = reserve_listener().await;
        // A normally filtered entry and a valid entry must both survive an unsafe resume.
        let mut checkpoint =
            checkpoint_with_invalid_publish("unsafe-resume", 7, PersistedQoS::AtLeastOnce);
        checkpoint
            .replay
            .extend(persisted_qos1_session_with_pkid("unsafe-resume", 9).replay);
        checkpoint.replay.extend(
            checkpoint_with_invalid_publish("unsafe-resume", 1, PersistedQoS::ExactlyOnce).replay,
        );
        let store = FaultSessionStore::new(Some(checkpoint.clone()));
        let mut options = MqttOptions::new("unsafe-resume", ("127.0.0.1", port));
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
            .set_broker_session_resume_policy(policy)
            .set_session_store(store.clone());
        let build = || {
            let builder = AsyncClient::builder(options.clone());
            #[cfg(feature = "bounded-publish")]
            let builder = builder.publish_budget(PublishBudgetLimits {
                max_outstanding: 1,
                max_bytes: 1024,
            });
            builder.build()
        };
        let broker = task::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut broker = TestBroker::from_socket(
                    socket,
                    ConnectBehavior::Accept {
                        session_saved: true,
                    },
                )
                .await;
                assert!(
                    broker.read_packet().await.is_none(),
                    "client must close without sending a packet"
                );
            }
            let mut broker = TestBroker::from_listener(
                listener,
                ConnectBehavior::Accept {
                    session_saved: false,
                },
            )
            .await;
            broker.read_publish().await.unwrap()
        });

        time::timeout(TEST_TIMEOUT, async {
            let (mut client, mut eventloop) = build();
            for attempt in 1..=2 {
                if attempt == 2 {
                    // A new process has to see the original checkpoint, too.
                    (client, eventloop) = build();
                }
                assert_matches!(eventloop.poll().await,
                    Err(ConnectionError::SessionRestore(SessionRestoreError::UnreplayableQoS2Publish { pkid: 1 })));
                assert_eq!(store.calls(), vec![StoreOperation::Load; attempt]);
                assert_eq!(store.current().as_ref(), Some(&checkpoint));
                assert!(eventloop.pending_is_empty());
                assert!(!eventloop.diagnostics().session.session_store_loaded);
                #[cfg(feature = "bounded-publish")]
                {
                    let budget = client.publish_budget_snapshot().unwrap();
                    assert_eq!(budget.outstanding, 0);
                    assert!(budget.recovery_pending);
                }
            }
            if reset {
                eventloop.reset_session_state();
                eventloop.options.set_clean_start(true);
            }
            assert_matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::ConnAck(ack)) if !ack.session_present);
            assert!(store.current().is_none());
            assert!(eventloop.pending_is_empty());
            #[cfg(feature = "bounded-publish")]
            assert!(!client.publish_budget_snapshot().unwrap().recovery_pending);
            client.publish("fresh", "new", PublishOptions::new(QoS::ExactlyOnce)).await.unwrap();
            assert_eq!(eventloop.poll().await.unwrap(), Event::Outgoing(Outgoing::Publish(1)));
            let fresh = broker.await.unwrap();
            assert_eq!(fresh.pkid, 1);
            assert!(!fresh.dup);
            assert_eq!(fresh.payload.as_ref(), b"new");
        }).await.unwrap();
    }
}

#[tokio::test]
async fn rejected_qos2_resumes_fail_each_authentication_before_a_compatible_retry() {
    use authority::Authority;
    use std::sync::atomic::Ordering;

    for asynchronous in [false, true] {
        let (listener, port) = reserve_listener().await;
        let mut checkpoint =
            checkpoint_with_invalid_publish("auth-resume", 7, PersistedQoS::ExactlyOnce);
        let store = FaultSessionStore::new(Some(checkpoint.clone()));
        let mut options = MqttOptions::new("auth-resume", ("127.0.0.1", port));
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
            .set_session_store(store.clone())
            .set_authentication_method(Some("test".into()));
        let sync = Arc::new(Mutex::new(Authority::default()));
        let async_auth = Arc::new(Authority::default());
        if asynchronous {
            options.set_async_authenticator(async_auth.clone());
        } else {
            options.set_authenticator(sync.clone());
        }
        let assert_callbacks = |failures, successes| {
            let sync = sync.lock().unwrap();
            let authority = if asynchronous { &*async_auth } else { &*sync };
            assert_eq!(authority.successes.load(Ordering::Relaxed), successes);
            assert_eq!(authority.failures.lock().unwrap().len(), failures);
        };
        let (_client, mut eventloop) = AsyncClient::builder(options).build();
        let broker = task::spawn(async move {
            let resumed = b"\x20\x0a\x01\x00\x07\x15\x00\x04test";
            let qos1_only = b"\x20\x0c\x01\x00\x09\x15\x00\x04test\x24\x01";
            for connack in [resumed.as_slice(), qos1_only.as_slice()] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut broker =
                    TestBroker::from_socket(socket, ConnectBehavior::StallAfterConnect).await;
                broker.framed.raw_connack(connack).await.unwrap();
                assert!(broker.read_packet().await.is_none());
            }
            let mut broker =
                TestBroker::from_listener(listener, ConnectBehavior::StallAfterConnect).await;
            broker.framed.raw_connack(resumed).await.unwrap();
            broker.read_publish().await.unwrap()
        });

        time::timeout(TEST_TIMEOUT, async {
            assert_matches!(
                eventloop.poll().await,
                Err(ConnectionError::SessionRestore(
                    SessionRestoreError::UnreplayableQoS2Publish { pkid: 7 }
                ))
            );
            assert_callbacks(1, 0);
            assert_eq!(store.current().as_ref(), Some(&checkpoint));

            // Repair the entry externally. The next broker still cannot replay QoS 2.
            let PersistedRequest::Publish(publish) = &mut checkpoint.replay[0] else {
                unreachable!()
            };
            publish.properties = None;
            store.state.lock().unwrap().session = Some(checkpoint.clone());
            assert_matches!(
                eventloop.poll().await,
                Err(ConnectionError::MqttState(StateError::QoSNotSupported {
                    requested: QoS::ExactlyOnce,
                    maximum: QoS::AtLeastOnce
                }))
            );
            assert_callbacks(2, 0);
            assert_eq!(store.calls(), [StoreOperation::Load, StoreOperation::Load]);
            assert_eq!(store.current(), Some(checkpoint));
            assert_eq!(
                eventloop.diagnostics().outbound.packet_identifiers_in_use,
                1
            );

            let mut failed = 0;
            loop {
                match eventloop.poll().await.unwrap() {
                    Event::Auth(AuthEvent::Failed {
                        kind: AuthExchangeKind::InitialConnect,
                        reason: AuthFailureReason::ConnectionClosed,
                        ..
                    }) => failed += 1,
                    Event::Auth(AuthEvent::Started { .. }) => {}
                    Event::Incoming(Packet::ConnAck(ack)) if ack.session_present => break,
                    event => panic!("unexpected connection event: {event:?}"),
                }
            }
            assert_eq!(failed, 2);
            assert_matches!(
                eventloop.poll().await.unwrap(),
                Event::Auth(AuthEvent::Succeeded {
                    kind: AuthExchangeKind::InitialConnect,
                    ..
                })
            );
            assert_callbacks(2, 1);
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(7))
            );
            let replay = broker.await.unwrap();
            assert_eq!(replay.pkid, 7);
            assert!(replay.dup);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn incompatible_connack_keeps_qos2_replay_for_a_later_connection() {
    let (listener, port) = reserve_listener().await;
    let mut checkpoint = persisted_qos1_session("qos2-capabilities");
    let PersistedRequest::Publish(publish) = &mut checkpoint.replay[0] else {
        unreachable!()
    };
    publish.qos = PersistedQoS::ExactlyOnce;
    publish.retain = true;
    let store = FaultSessionStore::new(Some(checkpoint.clone()));
    let mut options = MqttOptions::new("qos2-capabilities", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());
    let (_client, mut eventloop) = AsyncClient::builder(options).build();
    let broker = task::spawn(async move {
        // Session Present with Maximum QoS 1, then Retain Available 0.
        for (property, value) in [(0x24, 1), (0x25, 0)] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut broker =
                TestBroker::from_socket(socket, ConnectBehavior::StallAfterConnect).await;
            broker
                .framed
                .raw_connack(&[0x20, 5, 1, 0, 2, property, value])
                .await
                .unwrap();
            assert!(broker.read_packet().await.is_none());
        }
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: true,
            },
        )
        .await;
        broker.read_publish().await.unwrap()
    });

    time::timeout(TEST_TIMEOUT, async {
        assert_matches!(eventloop.poll().await, Err(ConnectionError::MqttState(StateError::QoSNotSupported {
            requested: QoS::ExactlyOnce, maximum: QoS::AtLeastOnce
        })));
        assert_matches!(eventloop.poll().await, Err(ConnectionError::MqttState(StateError::RetainNotSupported)));
        assert_eq!(eventloop.pending_len(), 1);
        assert_eq!(eventloop.diagnostics().outbound.packet_identifiers_in_use, 1);
        assert_eq!(store.current(), Some(checkpoint));
        assert_matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::ConnAck(ack)) if ack.session_present);
        assert_eq!(eventloop.poll().await.unwrap(), Event::Outgoing(Outgoing::Publish(1)));
        let replay = broker.await.unwrap();
        assert_eq!(replay.pkid, 1);
        assert!(replay.dup && replay.retain);
    }).await.unwrap();
}

#[tokio::test]
async fn replay_size_rejection_preserves_qos2_publish_and_packet_identifier() {
    use bytes::BytesMut;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    async fn read_packet(peer: &mut DuplexStream) -> Packet {
        let mut header = [0; 2];
        peer.read_exact(&mut header).await.unwrap();
        assert!(header[1] < 128);
        let mut frame = BytesMut::from(header.as_slice());
        frame.resize(2 + usize::from(header[1]), 0);
        peer.read_exact(&mut frame[2..]).await.unwrap();
        Packet::read(&mut frame, None).unwrap()
    }

    let mut checkpoint = persisted_qos1_session_with_pkid("replay-size", 6);
    for pkid in [7, 8] {
        checkpoint
            .replay
            .extend(persisted_qos1_session_with_pkid("replay-size", pkid).replay);
    }
    let PersistedRequest::Publish(publish) = &mut checkpoint.replay[1] else {
        unreachable!("expected persisted PUBLISH");
    };
    publish.qos = PersistedQoS::ExactlyOnce;
    publish.payload = vec![42; 32];

    let store = MemorySessionStore::new(Some(checkpoint.clone()));
    let (peer_tx, peer_rx) = flume::bounded(1);
    let mut options = MqttOptions::new("replay-size", "localhost");
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_keep_alive(0)
        .set_max_request_batch(1)
        .set_session_store(store.clone())
        .set_socket_connector(move |_, _| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send_async(peer).await.unwrap();
                Ok(client)
            }
        });
    let builder = AsyncClient::builder(options).capacity(4);
    #[cfg(feature = "bounded-publish")]
    let builder = builder.publish_budget(PublishBudgetLimits {
        max_outstanding: 3,
        max_bytes: 1024,
    });
    let (client, mut eventloop) = builder.build();
    #[cfg(not(feature = "bounded-publish"))]
    let _client = client;

    let broker = async {
        let mut peer = peer_rx.recv_async().await.unwrap();
        assert_matches!(read_packet(&mut peer).await, Packet::Connect(..));
        peer.write_all(b"\x20\x08\x01\0\x05\x27\0\0\0\x18")
            .await
            .unwrap();
        assert_matches!(read_packet(&mut peer).await, Packet::Publish(publish) if publish.pkid == 6);
        let mut remaining = Vec::new();
        peer.read_to_end(&mut remaining).await.unwrap();
        assert!(remaining.is_empty());

        let mut peer = peer_rx.recv_async().await.unwrap();
        assert_matches!(read_packet(&mut peer).await, Packet::Connect(..));
        peer.write_all(b"\x20\x03\x01\0\0").await.unwrap();
        for pkid in [6, 7, 8] {
            assert_matches!(read_packet(&mut peer).await, Packet::Publish(publish) if publish.pkid == pkid && publish.dup);
        }
        peer.write_all(b"\x50\x02\0\x07").await.unwrap();
        assert_matches!(read_packet(&mut peer).await, Packet::PubRel(rel) if rel.pkid == 7);
        peer.write_all(b"\x70\x02\0\x07").await.unwrap();
        peer
    };
    let client = async {
        assert_matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::ConnAck(ack)) if ack.session_present);
        assert_matches!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(6))
        );
        assert_matches!(
            eventloop.poll().await,
            Err(ConnectionError::MqttState(StateError::Deserialization(
                mqttbytes::Error::OutgoingPacketTooLarge { max: 24, .. }
            )))
        );
        assert_eq!(eventloop.pending_len(), 3);
        assert_eq!(
            eventloop.diagnostics().outbound.packet_identifiers_in_use,
            3
        );
        assert_eq!(store.current(), Some(checkpoint));
        #[cfg(feature = "bounded-publish")]
        assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 3);

        assert_matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::ConnAck(ack)) if ack.session_present);
        loop {
            if matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::PubComp(comp)) if comp.pkid == 7)
            {
                break;
            }
        }
        assert_eq!(
            eventloop.diagnostics().outbound.packet_identifiers_in_use,
            2
        );
        #[cfg(feature = "bounded-publish")]
        assert_eq!(client.publish_budget_snapshot().unwrap().outstanding, 2);
    };
    time::timeout(TEST_TIMEOUT, async {
        tokio::join!(broker, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restored_session_store_is_cleared_when_broker_has_no_session() {
    let (listener, port) = reserve_listener().await;
    let store = MemorySessionStore::new(Some(persisted_qos1_session("dummy")));
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store(store.clone());

    let broker = task::spawn(async move {
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
    });

    let (_client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let event = time::timeout(TEST_TIMEOUT, eventloop.poll())
        .await
        .expect("timed out waiting for fresh CONNACK")
        .unwrap();
    assert_matches!(
        event,
        Event::Incoming(Packet::ConnAck(ConnAck {
            code: ConnectReturnCode::Success,
            session_present: false,
            properties: None,
        }))
    );
    assert!(store.current().is_none());
    broker.await.unwrap();
}

#[tokio::test]
async fn reconnection_resumes_from_the_previous_state() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY));

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    time::timeout(TEST_TIMEOUT, async {
        let (connack, mut broker) = tokio::join!(
            eventloop.poll(),
            TestBroker::from_listener(
                listener,
                ConnectBehavior::Accept {
                    session_saved: false
                }
            ),
        );
        assert_matches!(
            connack.unwrap(),
            Event::Incoming(Packet::ConnAck(ConnAck {
                session_present: false,
                ..
            }))
        );

        let mut unacked = Vec::new();
        for payload in 1..=4 {
            client
                .publish(
                    "hello/world",
                    [payload],
                    PublishOptions::new(QoS::AtLeastOnce),
                )
                .await
                .unwrap();
            let outgoing = eventloop.poll().await.unwrap();
            let packet = broker
                .read_publish()
                .await
                .expect("missing initial publish");
            assert_eq!(outgoing, Event::Outgoing(Outgoing::Publish(packet.pkid)));
            assert_eq!(packet.payload.as_ref(), &[payload]);
            assert!(!packet.dup);

            if payload <= 2 {
                broker.ack(packet.pkid).await;
                assert_matches!(
                    eventloop.poll().await.unwrap(),
                    Event::Incoming(Packet::PubAck(ack)) if ack.pkid == packet.pkid
                );
            } else {
                unacked.push((payload, packet.pkid));
            }
        }

        // Have the replacement listener ready before closing the first connection.
        let listener = listener_on(port).await;
        drop(broker);
        assert_matches!(
            eventloop.poll().await,
            Err(ConnectionError::MqttState(StateError::ConnectionAborted))
        );

        let (connack, mut broker) = tokio::join!(
            eventloop.poll(),
            TestBroker::from_listener(
                listener,
                ConnectBehavior::Accept {
                    session_saved: true
                }
            ),
        );
        assert_matches!(
            connack.unwrap(),
            Event::Incoming(Packet::ConnAck(ConnAck {
                session_present: true,
                ..
            }))
        );

        for (payload, pkid) in unacked {
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(pkid))
            );
            let packet = broker
                .read_publish()
                .await
                .expect("missing replayed publish");
            assert_eq!(packet.payload.as_ref(), &[payload]);
            assert_eq!(packet.pkid, pkid);
            assert!(packet.dup);
        }
    })
    .await
    .expect("timed out waiting for persistent session replay");
}

#[tokio::test]
async fn reconnection_resends_unacked_packets_from_the_previous_connection_first() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_keep_alive(5)
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY));

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    task::spawn(async move {
        start_requests(10, QoS::AtLeastOnce, 1, client).await;
        time::sleep(Duration::from_secs(10)).await;
    });

    task::spawn(async move {
        run(&mut eventloop, true).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    for i in 1..=2 {
        let packet = broker.read_publish().await.unwrap();
        assert_eq!(i, packet.payload[0]);
    }

    let listener = listener_on(port).await;
    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: true,
        },
    )
    .await;
    for i in 1..=6 {
        let packet = broker.read_publish().await.unwrap();
        assert_eq!(i, packet.payload[0]);
    }
}

#[tokio::test]
async fn reconnection_with_out_of_order_pubacks_resends_oldest_unacked_publish_first() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_keep_alive(5)
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_outgoing_inflight_upper_limit(4);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(10).build();
    task::spawn(async move {
        start_requests(8, QoS::AtLeastOnce, 0, client).await;
        time::sleep(Duration::from_secs(10)).await;
    });

    task::spawn(async move {
        run(&mut eventloop, true).await.unwrap();
    });

    {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        let publishes = broker
            .wait_for_n_publishes(4, SETUP_TIMEOUT)
            .await
            .expect("didn't receive initial inflight publishes");
        for (index, publish) in publishes.iter().enumerate() {
            assert_eq!(
                publish.payload[0],
                u8::try_from(index + 1).expect("test payload index fits in u8")
            );
        }

        broker.ack(publishes[1].pkid).await;
    }

    let listener = listener_on(port).await;
    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: true,
        },
    )
    .await;
    let first_replayed = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("missing first replayed publish after reconnect");
    assert!(first_replayed.dup, "replayed QoS1 publish must set DUP=1");
    assert_eq!(first_replayed.payload[0], 1);
    broker.ack(first_replayed.pkid).await;
}

async fn accept_redirect_test_connection(
    eventloop: &mut EventLoop,
    peers: &flume::Receiver<tokio::io::DuplexStream>,
    session_saved: bool,
) -> TestBroker {
    let (event, broker) = time::timeout(PHASE_TIMEOUT, async {
        tokio::join!(eventloop.poll(), async {
            let peer = peers.recv_async().await.unwrap();
            TestBroker::from_socket(peer, ConnectBehavior::Accept { session_saved }).await
        })
    })
    .await
    .unwrap();
    assert_matches!(event.unwrap(), Event::Incoming(Packet::ConnAck(ack))
        if ack.session_present == session_saved);
    broker
}

async fn receive_broker_redirect(
    throttle: Duration,
    store: Option<MemorySessionStore>,
) -> (
    AsyncClient,
    EventLoop,
    flume::Receiver<tokio::io::DuplexStream>,
) {
    let (peer_tx, peers) = flume::bounded(1);
    let mut options = MqttOptions::new("redirect-controls", "origin.example");
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_session_store_scope("shared")
        .set_pending_throttle(throttle)
        .set_read_batch_size(2)
        .set_socket_connector(move |_, _| {
            let peer_tx = peer_tx.clone();
            async move {
                let (socket, peer) = tokio::io::duplex(1024);
                peer_tx.try_send(peer).unwrap();
                Ok(socket)
            }
        });
    if let Some(store) = store {
        options.set_session_store(store);
    }
    let (client, mut eventloop) = AsyncClient::builder(options).build();
    let mut origin = accept_redirect_test_connection(&mut eventloop, &peers, false).await;
    // Deliver a notification from the batch before the event loop resolves
    // the redirect, so the caller can enqueue work in that interval.
    origin
        .send_packet(Packet::Publish(Publish::new(
            "redirect/origin",
            QoS::AtMostOnce,
            "before redirect",
            None,
        )))
        .await;
    origin
        .send_packet(Packet::Disconnect(Disconnect {
            reason_code: DisconnectReasonCode::UseAnotherServer,
            properties: Some(DisconnectProperties {
                server_reference: Some("target.example".into()),
                session_expiry_interval: None,
                reason_string: None,
                user_properties: Vec::new(),
            }),
        }))
        .await;
    assert_matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::Publish(_))
    );
    (client, eventloop, peers)
}

fn temporary_target_policy() -> RedirectPolicy {
    RedirectPolicy::new(std::num::NonZeroUsize::new(2).unwrap(), |context| {
        let reference = &context.references[0];
        let mut profile =
            RedirectTargetProfile::isolated(reference.clone(), Transport::tcp()).unwrap();
        if reference.raw() == "target.example" {
            profile = profile
                .client_id(RedirectClientId::Reuse)
                .session(RedirectSession::Reuse {
                    store_scope: "shared".into(),
                });
        }
        RedirectDecision::follow(profile)
    })
}

#[tokio::test(start_paused = true)]
async fn pending_redirect_does_not_overwrite_a_replacement_store() {
    let (_client, mut eventloop, peers) = receive_broker_redirect(Duration::ZERO, None).await;
    let store = FaultSessionStore::new(Some(persisted_qos1_session_with_pkid(
        "redirect-controls",
        9,
    )));
    eventloop
        .options
        .set_session_store(store.clone())
        .set_redirect_policy(temporary_target_policy());

    assert_matches!(eventloop.poll().await.unwrap(), Event::Redirect(_));
    assert!(store.calls().is_empty());
    let mut target = accept_redirect_test_connection(&mut eventloop, &peers, true).await;
    assert_eq!(store.calls(), [StoreOperation::Load]);
    assert_matches!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::Publish(9))
    );
    let replay = target.read_publish().await.unwrap();
    assert!(replay.dup);
    assert_eq!(replay.pkid, 9);
    target.ack(replay.pkid).await;
    assert_matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::PubAck(_))
    );
    assert!(store.current().unwrap().replay.is_empty());
}

async fn fail_isolated_redirect(
    eventloop: &mut EventLoop,
    peers: &flume::Receiver<tokio::io::DuplexStream>,
    target: &mut TestBroker,
) {
    target
        .send_packet(Packet::Disconnect(Disconnect {
            reason_code: DisconnectReasonCode::UseAnotherServer,
            properties: Some(DisconnectProperties {
                server_reference: Some("isolated.example".into()),
                session_expiry_interval: None,
                reason_string: None,
                user_properties: Vec::new(),
            }),
        }))
        .await;
    assert_matches!(eventloop.poll().await.unwrap(), Event::Redirect(_));
    let (error, ()) = tokio::join!(eventloop.poll(), async {
        drop(peers.recv_async().await.unwrap());
    });
    assert_matches!(error, Err(ConnectionError::Redirect(_)));
}

#[tokio::test(start_paused = true)]
async fn chained_redirect_rollback_reloads_the_origin_after_a_store_change() {
    for scope in ["shared", "replacement"] {
        let original = MemorySessionStore::new(None);
        let (_client, mut driver, peers) =
            receive_broker_redirect(Duration::ZERO, Some(original.clone())).await;
        driver
            .options
            .set_redirect_policy(temporary_target_policy());
        assert_matches!(driver.poll().await.unwrap(), Event::Redirect(_));

        // The first hop allowed reuse, but CONNECT now belongs to a different store.
        let replacement = MemorySessionStore::new(Some(persisted_qos1_session_with_pkid(
            "redirect-controls",
            9,
        )));
        driver
            .options
            .set_session_store(replacement.clone())
            .set_session_store_scope(scope);
        let mut target = accept_redirect_test_connection(&mut driver, &peers, true).await;
        assert_matches!(
            driver.poll().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(9))
        );
        assert_eq!(target.read_publish().await.unwrap().pkid, 9);
        fail_isolated_redirect(&mut driver, &peers, &mut target).await;

        assert_eq!(
            driver.options.broker().tcp_address(),
            Some(("origin.example", 1883))
        );
        assert_eq!(driver.options.session_store_scope(), "shared");
        // Only a reload of the origin can supply this packet identifier.
        *original.session.lock().unwrap() = Some(persisted_qos1_session("redirect-controls"));
        let mut origin = accept_redirect_test_connection(&mut driver, &peers, true).await;
        assert_matches!(
            driver.poll().await.unwrap(),
            Event::Outgoing(Outgoing::Publish(1))
        );
        let replay = origin.read_publish().await.unwrap();
        assert!(replay.dup);
        assert_eq!(replay.pkid, 1);
        assert!(driver.pending_is_empty());
        assert_eq!(replacement.current().unwrap().replay.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn temporary_target_replay_requires_confirmed_session_continuity() {
    for resumed in [false, true] {
        for chained in [false, true] {
            let store = MemorySessionStore::new(None);
            let (client, mut eventloop, peers) =
                receive_broker_redirect(Duration::ZERO, Some(store.clone())).await;
            eventloop
                .options
                .set_redirect_policy(temporary_target_policy());
            assert_matches!(eventloop.poll().await.unwrap(), Event::Redirect(_));
            let mut target = accept_redirect_test_connection(&mut eventloop, &peers, resumed).await;
            client
                .try_publish("target", "pending", PublishOptions::at_least_once())
                .unwrap();
            assert_matches!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(_))
            );
            let publish = target.read_publish().await.unwrap();
            assert_eq!(
                store.current().is_some_and(|s| !s.replay.is_empty()),
                resumed
            );
            if chained {
                fail_isolated_redirect(&mut eventloop, &peers, &mut target).await;
            } else {
                drop(target);
                assert!(eventloop.poll().await.is_err());
            }
            assert_eq!(
                eventloop.options.broker().tcp_address(),
                Some(("origin.example", 1883))
            );
            assert_eq!(eventloop.pending_len(), usize::from(resumed));
            if resumed {
                let mut origin =
                    accept_redirect_test_connection(&mut eventloop, &peers, true).await;
                assert_matches!(
                    eventloop.poll().await.unwrap(),
                    Event::Outgoing(Outgoing::Publish(_))
                );
                let replay = origin.read_publish().await.unwrap();
                assert!(replay.dup);
                assert_eq!(replay.pkid, publish.pkid);
            } else {
                assert!(store.current().is_none());
                let (result, _origin) = tokio::join!(eventloop.poll(), async {
                    TestBroker::from_socket(
                        peers.recv_async().await.unwrap(),
                        ConnectBehavior::Accept {
                            session_saved: true,
                        },
                    )
                    .await
                });
                assert_matches!(result, Err(ConnectionError::SessionStateMismatch { .. }));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn unfollowed_redirect_keeps_the_reconnect_throttle() {
    let throttle = Duration::from_millis(100);
    for policy in [
        None,
        Some(RedirectPolicy::new(
            std::num::NonZeroUsize::new(1).unwrap(),
            |_| RedirectDecision::Reject,
        )),
    ] {
        let (client, mut eventloop, peers) = receive_broker_redirect(throttle, None).await;
        if let Some(policy) = policy {
            eventloop.options.set_redirect_policy(policy);
        }
        let _subscription = client
            .try_subscribe_tracked("redirect/controls", QoS::AtMostOnce)
            .unwrap();
        let error = eventloop.poll().await.unwrap_err();
        assert_matches!(
            error,
            ConnectionError::Redirect(error)
                if matches!(error.failure, RedirectFailure::Disabled | RedirectFailure::Rejected)
        );
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("origin.example", 1883))
        );
        let mut origin = accept_redirect_test_connection(&mut eventloop, &peers, true).await;

        let started = time::Instant::now();
        assert_matches!(
            time::timeout(PHASE_TIMEOUT, eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::Subscribe(_))
        );
        assert!(started.elapsed() >= throttle);
        assert_matches!(origin.read_packet().await, Some(Packet::Subscribe(_)));
    }
}

#[cfg(feature = "ordered-shutdown")]
async fn shutdown_from_redirect_callback(
    request_shutdown: impl Fn(&AsyncClient) -> DisconnectNotice + Send + Sync + 'static,
) -> (Result<Event, ConnectionError>, DisconnectNoticeError) {
    let (client, mut eventloop, peers) =
        receive_broker_redirect(Duration::from_millis(100), None).await;
    let _subscription = client
        .try_subscribe_tracked("redirect/controls", QoS::AtMostOnce)
        .unwrap();
    let (notice_tx, notice_rx) = flume::bounded(1);
    eventloop.options.set_redirect_policy(RedirectPolicy::new(
        std::num::NonZeroUsize::new(1).unwrap(),
        move |context| {
            notice_tx.try_send(request_shutdown(&client)).unwrap();
            RedirectDecision::follow(
                RedirectTargetProfile::isolated(context.references[0].clone(), Transport::tcp())
                    .unwrap()
                    .client_id(RedirectClientId::Reuse)
                    .session(RedirectSession::Reuse {
                        store_scope: "shared".into(),
                    }),
            )
        },
    ));

    let result = eventloop.poll().await;
    let notice_error = notice_rx
        .try_recv()
        .unwrap()
        .wait_async()
        .await
        .unwrap_err();
    assert_matches!(eventloop.poll().await, Err(ConnectionError::RequestsDone));
    assert_eq!(
        eventloop.options.broker().tcp_address(),
        Some(("origin.example", 1883))
    );
    assert!(
        peers.is_empty(),
        "the redirect target should never be contacted"
    );
    (result, notice_error)
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test(start_paused = true)]
async fn ordered_disconnect_from_redirect_callback_prevents_following_redirect() {
    let (result, notice_error) =
        shutdown_from_redirect_callback(|client| client.try_disconnect_after_queued().unwrap())
            .await;
    assert_matches!(
        result,
        Err(ConnectionError::OrderedDisconnect(
            DisconnectNoticeError::Redirected
        ))
    );
    assert_matches!(notice_error, DisconnectNoticeError::Redirected);
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test(start_paused = true)]
async fn ordered_disconnect_from_redirect_callback_honors_expired_deadlines() {
    for timeout in [Duration::ZERO, Duration::from_millis(1)] {
        let (result, notice_error) = shutdown_from_redirect_callback(move |client| {
            let notice = client
                .try_disconnect_after_queued_with_timeout(timeout)
                .unwrap();
            // The fence uses std::time::Instant even with Tokio time paused.
            std::thread::sleep(timeout);
            notice
        })
        .await;
        assert_matches!(
            result,
            Err(ConnectionError::OrderedDisconnect(
                DisconnectNoticeError::DisconnectTimeout
            ))
        );
        assert_matches!(notice_error, DisconnectNoticeError::DisconnectTimeout);
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test(start_paused = true)]
async fn ordered_disconnect_from_redirect_callback_yields_to_immediate_disconnect() {
    let (result, notice_error) = shutdown_from_redirect_callback(|client| {
        let notice = client.try_disconnect_after_queued().unwrap();
        client.try_disconnect_now().unwrap();
        notice
    })
    .await;
    assert_matches!(result, Err(ConnectionError::RequestsDone));
    assert_matches!(notice_error, DisconnectNoticeError::SupersededByImmediate);
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test(start_paused = true)]
async fn ordered_disconnect_keeps_shutdown_errors_across_connect_redirects() {
    use rumqttc::mqttbytes::v5::ConnAckProperties;

    for (preserve_session, immediate) in [(true, false), (false, false), (false, true)] {
        let (client, mut eventloop, peers) =
            receive_broker_redirect(Duration::from_millis(100), None).await;
        let observation = ConnectionObservation::default();
        eventloop.set_connection_observation(observation.clone());
        let (notice_tx, notice_rx) = flume::bounded(1);
        let (tracked_tx, tracked_rx) = flume::bounded(1);
        eventloop.options.set_redirect_policy(RedirectPolicy::new(
            std::num::NonZeroUsize::new(2).unwrap(),
            move |context| {
                if context.attempt == 2 {
                    assert_eq!(context.outcome.source, RedirectSource::ConnAck);
                    if immediate {
                        let publish = client
                            .try_publish_tracked(
                                "redirect/publish",
                                "on the target",
                                PublishOptions::new(QoS::AtLeastOnce),
                            )
                            .unwrap();
                        let subscribe = client
                            .try_subscribe_tracked("redirect/controls", QoS::AtMostOnce)
                            .unwrap();
                        tracked_tx.try_send((publish, subscribe)).unwrap();
                    }
                    notice_tx
                        .try_send(client.try_disconnect_after_queued().unwrap())
                        .unwrap();
                    if immediate {
                        client.try_disconnect_now().unwrap();
                    }
                }
                let profile = RedirectTargetProfile::isolated(
                    context.references[0].clone(),
                    Transport::tcp(),
                )
                .unwrap();
                let profile = if preserve_session {
                    profile
                        .client_id(RedirectClientId::Reuse)
                        .session(RedirectSession::Reuse {
                            store_scope: "shared".into(),
                        })
                } else {
                    profile
                };
                RedirectDecision::follow(profile)
            },
        ));
        assert_matches!(eventloop.poll().await.unwrap(), Event::Redirect(_));
        assert_eq!(
            observation.snapshot().route,
            ConnectionRoute::TemporaryTarget
        );

        let (result, ()) = time::timeout(PHASE_TIMEOUT, async {
            tokio::join!(eventloop.poll(), async {
                let peer = peers.recv_async().await.unwrap();
                let mut target =
                    TestBroker::from_socket(peer, ConnectBehavior::StallAfterConnect).await;
                target
                    .framed
                    .connack(ConnAck {
                        code: ConnectReturnCode::UseAnotherServer,
                        session_present: false,
                        properties: Some(ConnAckProperties {
                            server_reference: Some("second-target.example".into()),
                            session_expiry_interval: None,
                            receive_max: None,
                            max_qos: None,
                            retain_available: None,
                            max_packet_size: None,
                            assigned_client_identifier: None,
                            topic_alias_max: None,
                            reason_string: None,
                            user_properties: Vec::new(),
                            wildcard_subscription_available: None,
                            subscription_identifiers_available: None,
                            shared_subscription_available: None,
                            server_keep_alive: None,
                            response_information: None,
                            authentication_method: None,
                            authentication_data: None,
                        }),
                    })
                    .await
                    .unwrap();
            })
        })
        .await
        .unwrap();
        let notice = notice_rx.try_recv().unwrap().wait_async().await;
        if immediate {
            assert_matches!(result, Err(ConnectionError::RequestsDone));
            assert_matches!(notice, Err(DisconnectNoticeError::SupersededByImmediate));
            let (publish, subscribe) = tracked_rx.try_recv().unwrap();
            assert_matches!(
                publish.wait_async().await,
                Err(PublishNoticeError::ShutdownSupersededByImmediate)
            );
            assert_matches!(
                subscribe.wait_async().await,
                Err(SubscribeNoticeError::ShutdownSupersededByImmediate)
            );
        } else {
            assert_matches!(
                result,
                Err(ConnectionError::OrderedDisconnect(
                    DisconnectNoticeError::Redirected
                ))
            );
            assert_matches!(notice, Err(DisconnectNoticeError::Redirected));
        }
        assert_matches!(eventloop.poll().await, Err(ConnectionError::RequestsDone));
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some(("origin.example", 1883))
        );
        assert_eq!(observation.snapshot().route, ConnectionRoute::Origin);
        assert!(
            peers.is_empty(),
            "the second target should never be contacted"
        );
    }
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test(start_paused = true)]
async fn ordered_disconnect_flushes_after_redirect_resolution_on_a_fresh_session() {
    for follow in [true, false] {
        let (client, mut eventloop, peers) =
            receive_broker_redirect(Duration::from_millis(100), None).await;
        let (notice_tx, notice_rx) = flume::bounded(1);
        let callback_client = client.clone();
        eventloop.options.set_redirect_policy(RedirectPolicy::new(
            std::num::NonZeroUsize::new(1).unwrap(),
            move |context| {
                notice_tx
                    .try_send(
                        callback_client
                            .try_subscribe_tracked("redirect/controls", QoS::AtMostOnce)
                            .unwrap(),
                    )
                    .unwrap();
                if !follow {
                    return RedirectDecision::Reject;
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
                    }),
                )
            },
        ));
        let result = eventloop.poll().await;
        let broker = if follow {
            assert_matches!(result.unwrap(), Event::Redirect(_));
            "target.example"
        } else {
            assert_matches!(
                result.unwrap_err(),
                ConnectionError::Redirect(error) if matches!(error.failure, RedirectFailure::Rejected)
            );
            "origin.example"
        };
        assert_eq!(
            eventloop.options.broker().tcp_address(),
            Some((broker, 1883))
        );
        let subscription = notice_rx.try_recv().unwrap();
        let disconnect = client.try_disconnect_after_queued().unwrap();
        let mut broker = accept_redirect_test_connection(&mut eventloop, &peers, false).await;

        assert_matches!(
            time::timeout(PHASE_TIMEOUT, eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::Disconnect)
        );
        assert_matches!(broker.read_packet().await, Some(Packet::Disconnect(_)));
        disconnect.wait_async().await.unwrap();
        assert_eq!(
            subscription.wait_async().await.unwrap_err(),
            SubscribeNoticeError::SessionReset
        );
    }
}

#[tokio::test(start_paused = true)]
async fn throttled_replay_preserves_pubrel_wire_order_across_reconnects() {
    async fn read_pubrel(broker: &mut TestBroker, publish_replayed: &mut bool) -> u16 {
        loop {
            match broker.read_packet().await.unwrap() {
                Packet::PingReq => broker.pingresp().await,
                Packet::Publish(publish) => {
                    assert!(publish.dup);
                    assert_eq!(publish.pkid, 2);
                    assert!(!*publish_replayed);
                    *publish_replayed = true;
                    // Return PUBREC before the next replay deadline.
                    broker.pubrec(publish.pkid).await;
                }
                Packet::PubRel(pubrel) => return pubrel.pkid,
                packet => panic!("unexpected packet during replay: {packet:?}"),
            }
        }
    }

    let (peer_tx, peer_rx) = flume::bounded(1);
    let mut options = MqttOptions::new("pubrel-replay-order", "localhost");
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY))
        .set_keep_alive(1)
        .set_pending_throttle(Duration::from_millis(2500))
        .set_max_request_batch(2)
        .set_socket_connector(move |_, _| {
            let peer_tx = peer_tx.clone();
            async move {
                let (client, peer) = tokio::io::duplex(1024);
                peer_tx.send_async(peer).await.unwrap();
                Ok(client)
            }
        });
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(2).build();
    let client_task = task::spawn(async move {
        let mut interruptions = 0;
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::PubComp(pubcomp))) if pubcomp.pkid == 2 => break,
                Ok(_) => {}
                Err(ConnectionError::MqttState(StateError::ConnectionAborted)) => {
                    interruptions += 1
                }
                Err(error) => panic!("unexpected client error: {error}"),
            }
        }
        assert_eq!(interruptions, 2);
    });

    time::timeout(TEST_TIMEOUT, async {
        let peer = peer_rx.recv_async().await.unwrap();
        let mut broker = TestBroker::from_socket(peer, ConnectBehavior::Accept { session_saved: false }).await;
        for pkid in 1..=2 {
            client
                .publish("test/qos2", vec![pkid], PublishOptions::new(QoS::ExactlyOnce))
                .await
                .unwrap();
            assert_matches!(broker.read_publish().await, Some(publish)
                if publish.pkid == u16::from(pkid) && !publish.dup);
        }
        broker.pubrec(1).await;
        assert_matches!(broker.read_packet().await, Some(Packet::PubRel(pubrel)) if pubrel.pkid == 1);
        drop(broker);

        for interrupted in [true, false] {
            let peer = peer_rx.recv_async().await.unwrap();
            let mut broker = TestBroker::from_socket(peer, ConnectBehavior::Accept { session_saved: true }).await;
            // Keepalive must still run before the first replay delay expires.
            assert_matches!(broker.read_packet().await, Some(Packet::PingReq));
            broker.pingresp().await;

            let mut publish_replayed = false;
            let pkid = read_pubrel(&mut broker, &mut publish_replayed).await;
            assert_eq!(pkid, 1, "the older PUBREL must go out first");
            if interrupted {
                continue;
            }
            broker.pubcomp(pkid).await;

            let pkid = read_pubrel(&mut broker, &mut publish_replayed).await;
            assert_eq!(pkid, 2);
            assert!(publish_replayed);
            broker.pubcomp(pkid).await;
            client_task.await.unwrap();
            break;
        }
    })
    .await
    .expect("timed out waiting for QoS 2 replay");
}

#[tokio::test]
async fn reconnection_replays_pubrel_with_original_packet_identifier() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_keep_alive(5)
        .set_clean_start(false)
        .set_session_expiry_interval(Some(PERSISTENT_SESSION_EXPIRY));

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    let client_task = task::spawn(async move {
        client
            .publish(
                "test/qos2/replay",
                "qos2-replay",
                PublishOptions::new(QoS::ExactlyOnce),
            )
            .await
            .unwrap();
        time::sleep(Duration::from_secs(10)).await;
    });

    let eventloop_task = task::spawn(async move {
        run(&mut eventloop, true).await.unwrap();
    });

    let first_pkid = {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;

        let publish = broker
            .read_publish_with_timeout(PHASE_TIMEOUT)
            .await
            .expect("expected initial QoS2 publish before disconnect");
        assert_eq!(publish.qos, QoS::ExactlyOnce);
        let pkid = publish.pkid;
        broker.pubrec(pkid).await;

        match broker
            .read_packet_with_timeout(PHASE_TIMEOUT)
            .await
            .expect("expected PUBREL after PUBREC")
        {
            Packet::PubRel(pubrel) => assert_eq!(pubrel.pkid, pkid),
            packet => panic!("expected PUBREL after PUBREC, got {packet:?}"),
        }

        pkid
    };

    let listener = listener_on(port).await;
    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: true,
        },
    )
    .await;

    match broker
        .read_packet_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("expected replayed PUBREL after reconnect")
    {
        Packet::PubRel(pubrel) => {
            assert_eq!(pubrel.pkid, first_pkid);
            broker.pubcomp(pubrel.pkid).await;
        }
        packet => panic!("expected replayed PUBREL after reconnect, got {packet:?}"),
    }

    client_task.abort();
    assert!(client_task.await.is_err(), "client task should be aborted");
    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );
}

#[tokio::test]
async fn disconnect_closes_transport_before_the_next_poll() {
    #[derive(Debug)]
    enum Mode {
        #[cfg(feature = "ordered-shutdown")]
        Ordered,
        Graceful,
        Immediate,
    }

    for mode in [
        #[cfg(feature = "ordered-shutdown")]
        Mode::Ordered,
        Mode::Graceful,
        Mode::Immediate,
    ] {
        time::timeout(TEST_TIMEOUT, async {
            let (listener, port) = reserve_listener().await;
            let options = MqttOptions::new("disconnect-eof", ("127.0.0.1", port));
            let (client, mut eventloop) = AsyncClient::builder(options).build();
            let accept = TestBroker::from_listener(
                listener,
                ConnectBehavior::Accept {
                    session_saved: false,
                },
            );
            let (connected, mut broker) = tokio::join!(eventloop.poll(), accept);
            assert_matches!(connected, Ok(Event::Incoming(Packet::ConnAck(_))));

            #[cfg(feature = "ordered-shutdown")]
            let mut notice = None;
            match mode {
                #[cfg(feature = "ordered-shutdown")]
                Mode::Ordered => notice = Some(client.try_disconnect_after_queued().unwrap()),
                Mode::Graceful => client.try_disconnect().unwrap(),
                Mode::Immediate => client.try_disconnect_now().unwrap(),
            }
            assert_matches!(
                eventloop.poll().await,
                Ok(Event::Outgoing(Outgoing::Disconnect))
            );
            #[cfg(feature = "ordered-shutdown")]
            if let Some(notice) = notice {
                notice.wait_async().await.unwrap();
            }

            assert_matches!(broker.read_packet().await, Some(Packet::Disconnect(_)));
            assert!(broker.incoming.is_empty());
            // The broker maps EOF on a packet boundary to ConnectionAborted.
            let eof = broker.framed.readb(&mut broker.incoming).await.unwrap_err();
            assert_eq!(eof.kind(), ErrorKind::ConnectionAborted);

            #[cfg(not(feature = "ordered-shutdown"))]
            assert_matches!(
                client.try_subscribe_tracked("after/shutdown", QoS::AtLeastOnce),
                Err(ClientError::RequestChannelDisconnected(_))
            );
            let diagnostics = eventloop.diagnostics();
            assert!(diagnostics.disconnect_complete);
            assert!(!diagnostics.connected);
            assert!(diagnostics.session.connack.is_none());
            assert_matches!(eventloop.poll().await, Err(ConnectionError::RequestsDone));
        })
        .await
        .unwrap_or_else(|_| panic!("{mode:?} disconnect did not close the transport"));
    }
}

#[tokio::test]
async fn graceful_disconnect_completes_qos2_handshakes_before_disconnect() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("issue-1031", ("127.0.0.1", port));
    options.set_keep_alive(5);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(16).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let client_task = task::spawn(async move {
        for _ in 0..10 {
            client
                .publish(
                    "test/topic",
                    "Test payload.",
                    PublishOptions::new(QoS::ExactlyOnce),
                )
                .await
                .unwrap();
        }
        client.disconnect().await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let mut pubrels = Vec::new();
    let mut disconnect_seen = false;

    while !disconnect_seen {
        let event = time::timeout(PHASE_TIMEOUT, broker.tick())
            .await
            .expect("timed out waiting for graceful disconnect packets");
        match event {
            Event::Incoming(Packet::Publish(publish)) => {
                assert!(
                    !disconnect_seen,
                    "PUBLISH observed after terminal DISCONNECT"
                );
                broker.pubrec(publish.pkid).await;
            }
            Event::Incoming(Packet::PubRel(pubrel)) => {
                assert!(
                    !disconnect_seen,
                    "PUBREL observed after terminal DISCONNECT"
                );
                pubrels.push(pubrel.pkid);
                broker.pubcomp(pubrel.pkid).await;
            }
            Event::Incoming(Packet::Disconnect(_)) => {
                disconnect_seen = true;
            }
            event => panic!("unexpected broker event while draining QoS2: {event:?}"),
        }
    }

    assert_eq!(pubrels.len(), 10);
    assert_eq!(pubrels, (1..=10).collect::<Vec<_>>());

    client_task.await.unwrap();
    eventloop_task.await.unwrap().unwrap();
    assert!(
        broker
            .read_packet_with_timeout(Duration::from_millis(100))
            .await
            .is_none(),
        "DISCONNECT must be terminal"
    );
}

async fn assert_graceful_disconnect_overtakes_flow_controlled_publish(
    with_properties_timeout: bool,
) {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("queued-publish-properties-disconnect", ("127.0.0.1", port));
    options
        .set_outgoing_inflight_upper_limit(1)
        .set_max_request_batch(1);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(16).build();
    let (disconnect_event_tx, disconnect_event_rx) = oneshot::channel();
    let eventloop_task = task::spawn(async move {
        let mut disconnect_event_tx = Some(disconnect_event_tx);
        loop {
            match eventloop.poll().await {
                Ok(Event::Outgoing(Outgoing::Disconnect)) => {
                    if let Some(tx) = disconnect_event_tx.take() {
                        let _unused = tx.send(());
                    }
                }
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let client_task = task::spawn(async move {
        client
            .publish(
                "test/qos1/first",
                "first",
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();
        client
            .publish(
                "test/qos1/unsent",
                "unsent",
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();
        if with_properties_timeout {
            client
                .disconnect_with(
                    rumqttc::DisconnectOptions::graceful_with_timeout(Duration::from_secs(2))
                        .reason(DisconnectReasonCode::NormalDisconnection)
                        .properties(DisconnectProperties {
                            session_expiry_interval: Some(0),
                            reason_string: None,
                            user_properties: Vec::new(),
                            server_reference: None,
                        }),
                )
                .await
                .unwrap();
        } else {
            client.disconnect().await.unwrap();
        }
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    let publish = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("expected first QoS1 publish before graceful disconnect");
    assert_eq!(publish.pkid, 1);
    assert_eq!(publish.qos, QoS::AtLeastOnce);
    broker.ack(publish.pkid).await;

    match broker
        .read_packet_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("expected DISCONNECT after first QoS1 publish completed")
    {
        Packet::Disconnect(disconnect) => {
            assert_eq!(
                disconnect.reason_code,
                DisconnectReasonCode::NormalDisconnection
            );
        }
        packet => panic!("unsent queued publish must not delay graceful disconnect: {packet:?}"),
    }

    client_task.await.unwrap();
    time::timeout(PHASE_TIMEOUT, disconnect_event_rx)
        .await
        .expect("event loop did not emit Outgoing(Disconnect)")
        .expect("disconnect event waiter dropped");
    eventloop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn graceful_disconnect_does_not_wait_for_unsent_flow_controlled_publish() {
    assert_graceful_disconnect_overtakes_flow_controlled_publish(false).await;
}

#[tokio::test]
async fn graceful_disconnect_with_properties_timeout_does_not_wait_for_unsent_flow_controlled_publish()
 {
    assert_graceful_disconnect_overtakes_flow_controlled_publish(true).await;
}

#[cfg(not(feature = "ordered-shutdown"))]
#[tokio::test]
#[ignore = "pending ordered-disconnect API: current disconnect is intentionally used as a failing placeholder"]
async fn ordered_disconnect_waits_for_flow_controlled_publish_before_disconnect() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("ordered-disconnect-pending", ("127.0.0.1", port));
    options
        .set_outgoing_inflight_upper_limit(1)
        .set_max_request_batch(1);
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(16).build();
    let eventloop_task = task::spawn(async move { while eventloop.poll().await.is_ok() {} });
    let client_task = task::spawn(async move {
        client
            .publish("ordered/a", "a", PublishOptions::new(QoS::AtLeastOnce))
            .await
            .unwrap();
        client
            .publish("ordered/b", "b", PublishOptions::new(QoS::AtLeastOnce))
            .await
            .unwrap();
        // TODO: replace with the future ordered-disconnect operation. Using disconnect() here
        // deliberately makes this ignored executable specification fail at the semantic gap.
        client.disconnect().await.unwrap();
    });
    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let first = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("publish A");
    assert_eq!(first.topic, b"ordered/a"[..]);
    broker.ack(first.pkid).await;
    let second = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("ordered disconnect must send B before DISCONNECT");
    assert_eq!(second.topic, b"ordered/b"[..]);
    broker.ack(second.pkid).await;
    assert!(matches!(
        broker.read_packet_with_timeout(PHASE_TIMEOUT).await,
        Some(Packet::Disconnect(_))
    ));
    client_task.await.unwrap();
    eventloop_task.await.unwrap();
}

#[cfg(feature = "ordered-shutdown")]
#[tokio::test]
async fn ordered_disconnect_waits_for_flow_controlled_publish_before_disconnect() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("ordered-disconnect-pending", ("127.0.0.1", port));
    options
        .set_outgoing_inflight_upper_limit(1)
        .set_max_request_batch(1);
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(16).build();
    let eventloop_task = task::spawn(async move { while eventloop.poll().await.is_ok() {} });
    let client_task = task::spawn(async move {
        client
            .publish("ordered/a", "a", PublishOptions::new(QoS::AtLeastOnce))
            .await
            .unwrap();
        client
            .publish("ordered/b", "b", PublishOptions::new(QoS::AtLeastOnce))
            .await
            .unwrap();
        client
            .disconnect_after_queued_with_timeout(PHASE_TIMEOUT)
            .await
            .unwrap()
            .wait_async()
            .await
            .unwrap();
    });
    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let first = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("publish A");
    assert_eq!(first.topic, b"ordered/a"[..]);
    broker.ack(first.pkid).await;
    let second = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("ordered disconnect must send B before DISCONNECT");
    assert_eq!(second.topic, b"ordered/b"[..]);
    broker.ack(second.pkid).await;
    assert!(matches!(
        broker.read_packet_with_timeout(PHASE_TIMEOUT).await,
        Some(Packet::Disconnect(_))
    ));
    client_task.await.unwrap();
    eventloop_task.await.unwrap();
}

#[tokio::test]
async fn graceful_disconnect_with_properties_drains_mixed_qos_before_disconnect() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("mixed-qos-properties-disconnect", ("127.0.0.1", port));
    options.set_keep_alive(5);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(16).build();
    let (disconnect_event_tx, disconnect_event_rx) = oneshot::channel();
    let eventloop_task = task::spawn(async move {
        let mut disconnect_event_tx = Some(disconnect_event_tx);
        loop {
            match eventloop.poll().await {
                Ok(Event::Outgoing(Outgoing::Disconnect)) => {
                    if let Some(tx) = disconnect_event_tx.take() {
                        match tx.send(()) {
                            Ok(()) | Err(()) => {}
                        }
                    }
                }
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let client_task = task::spawn(async move {
        client
            .publish(
                "test/qos2/one",
                "qos2-one",
                PublishOptions::new(QoS::ExactlyOnce),
            )
            .await
            .unwrap();
        client
            .publish(
                "test/qos1/two",
                "qos1-two",
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();
        client
            .publish(
                "test/qos1/three",
                "qos1-three",
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();
        client
            .publish(
                "test/qos2/four",
                "qos2-four",
                PublishOptions::new(QoS::ExactlyOnce),
            )
            .await
            .unwrap();
        client
            .disconnect_with(
                rumqttc::DisconnectOptions::graceful_with_timeout(Duration::from_secs(2))
                    .reason(DisconnectReasonCode::NormalDisconnection)
                    .properties(DisconnectProperties {
                        session_expiry_interval: Some(0),
                        reason_string: None,
                        user_properties: Vec::new(),
                        server_reference: None,
                    }),
            )
            .await
            .unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;

    let mut first_pubrel_seen = false;
    let mut fourth_pubrel_seen = false;
    let mut qos1_acks_sent = 0;
    let mut first_pubcomp_sent = false;
    let mut fourth_pubcomp_sent = false;
    let mut disconnect_seen = false;

    while !disconnect_seen {
        let event = time::timeout(PHASE_TIMEOUT, broker.tick())
            .await
            .expect("timed out waiting for mixed QoS graceful disconnect packets");
        match event {
            Event::Incoming(Packet::Publish(publish)) => match (publish.pkid, publish.qos) {
                (1, QoS::ExactlyOnce) => broker.pubrec(publish.pkid).await,
                (2 | 3, QoS::AtLeastOnce) => {
                    broker.ack(publish.pkid).await;
                    qos1_acks_sent += 1;
                    if first_pubrel_seen && qos1_acks_sent == 2 && !first_pubcomp_sent {
                        broker.pubcomp(1).await;
                        first_pubcomp_sent = true;
                    }
                }
                (4, QoS::ExactlyOnce) => broker.pubrec(publish.pkid).await,
                _ => panic!("unexpected publish while draining mixed QoS: {publish:?}"),
            },
            Event::Incoming(Packet::PubRel(pubrel)) if pubrel.pkid == 1 => {
                first_pubrel_seen = true;
                if qos1_acks_sent == 2 && !first_pubcomp_sent {
                    broker.pubcomp(pubrel.pkid).await;
                    first_pubcomp_sent = true;
                }
            }
            Event::Incoming(Packet::PubRel(pubrel)) if pubrel.pkid == 4 => {
                fourth_pubrel_seen = true;
                if !fourth_pubcomp_sent {
                    broker.pubcomp(pubrel.pkid).await;
                    fourth_pubcomp_sent = true;
                }
            }
            Event::Incoming(Packet::Disconnect(_)) => {
                disconnect_seen = true;
            }
            event => panic!("unexpected broker event while draining mixed QoS: {event:?}"),
        }
    }

    assert!(first_pubrel_seen);
    assert!(fourth_pubrel_seen);
    assert!(first_pubcomp_sent);
    assert!(fourth_pubcomp_sent);
    client_task.await.unwrap();
    time::timeout(PHASE_TIMEOUT, disconnect_event_rx)
        .await
        .expect("event loop did not emit Outgoing(Disconnect)")
        .expect("disconnect event waiter dropped");
    eventloop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn graceful_disconnect_timeout_does_not_send_disconnect() {
    let (listener, port) = reserve_listener().await;
    let options = MqttOptions::new("issue-1031-timeout", ("127.0.0.1", port));

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(error) => return error,
            }
        }
    });

    let client_task = task::spawn(async move {
        client
            .publish(
                "test/topic",
                "Test payload.",
                PublishOptions::new(QoS::ExactlyOnce),
            )
            .await
            .unwrap();
        client
            .disconnect_with_timeout(Duration::from_millis(50))
            .await
            .unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    let publish = broker
        .read_publish_with_timeout(PHASE_TIMEOUT)
        .await
        .expect("expected QoS2 publish before disconnect timeout");
    assert_eq!(publish.qos, QoS::ExactlyOnce);

    client_task.await.unwrap();
    let error = eventloop_task.await.unwrap();
    assert!(matches!(error, ConnectionError::DisconnectTimeout));
    assert!(
        broker
            .read_packet_with_timeout(Duration::from_millis(100))
            .await
            .is_none(),
        "timed-out graceful disconnect must not send DISCONNECT"
    );
}

#[tokio::test]
async fn disconnect_now_sends_disconnect_without_waiting_for_qos2_completion() {
    let (listener, port) = reserve_listener().await;
    let options = MqttOptions::new("issue-1031-now", ("127.0.0.1", port));

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let client_task = task::spawn(async move {
        client
            .publish(
                "test/topic",
                "Test payload.",
                PublishOptions::new(QoS::ExactlyOnce),
            )
            .await
            .unwrap();
        client.disconnect_now().await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    match time::timeout(PHASE_TIMEOUT, broker.tick())
        .await
        .expect("timed out waiting for immediate disconnect")
    {
        Event::Incoming(Packet::Disconnect(_)) => {}
        Event::Incoming(Packet::Publish(publish)) => {
            assert_eq!(publish.qos, QoS::ExactlyOnce);
            match time::timeout(PHASE_TIMEOUT, broker.tick())
                .await
                .expect("timed out waiting for immediate disconnect after publish")
            {
                Event::Incoming(Packet::Disconnect(_)) => {}
                event => panic!("expected immediate DISCONNECT after publish, got {event:?}"),
            }
        }
        event => panic!("expected immediate DISCONNECT, got {event:?}"),
    }

    client_task.await.unwrap();
    eventloop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn disconnect_now_wakes_idle_eventloop() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("issue-1031-now-idle", ("127.0.0.1", port));
    options.set_keep_alive(60);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    let eventloop_task = task::spawn(async move {
        loop {
            match eventloop.poll().await {
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::Accept {
            session_saved: false,
        },
    )
    .await;
    time::sleep(Duration::from_millis(100)).await;

    client.disconnect_now().await.unwrap();

    match time::timeout(PHASE_TIMEOUT, broker.tick())
        .await
        .expect("timed out waiting for idle immediate disconnect")
    {
        Event::Incoming(Packet::Disconnect(_)) => {}
        event => panic!("expected immediate DISCONNECT from idle eventloop, got {event:?}"),
    }

    drop(client);
    eventloop_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn reconnection_clean_start_drops_pending_packets_after_reconnect() {
    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options
        .set_outgoing_inflight_upper_limit(2)
        .set_keep_alive(2)
        .set_clean_start(true);

    let broker = task::spawn(async move {
        let mut broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        let publish = broker
            .read_publish_with_timeout(SETUP_TIMEOUT)
            .await
            .expect("missing publish before forced disconnect");
        assert_eq!(publish.pkid, 1);
        drop(broker);

        tokio::time::sleep(Duration::from_millis(200)).await;

        let listener = listener_on(port).await;
        let _broker = TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false,
            },
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(5).build();
    let client_guard = client.clone();
    let requests = task::spawn(async move {
        start_requests(3, QoS::AtLeastOnce, 0, client).await;
    });

    let mut saw_publish = false;
    let mut saw_disconnect = false;
    time::timeout(TEST_TIMEOUT, async {
        loop {
            match eventloop.poll().await {
                Ok(Event::Outgoing(Outgoing::Publish(_))) => saw_publish = true,
                Ok(Event::Incoming(Packet::ConnAck(ConnAck {
                    code: ConnectReturnCode::Success,
                    session_present: false,
                    properties: None,
                }))) if saw_disconnect => {
                    assert!(eventloop.pending_is_empty());
                    assert!(eventloop.state.collision.is_none());
                    break;
                }
                Ok(_) => {}
                Err(ConnectionError::RequestsDone) => panic!("eventloop ended before reconnect"),
                Err(_) if saw_publish => saw_disconnect = true,
                Err(error) => panic!("poll failed before first publish: {error:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for clean-start reconnect");

    drop(client_guard);
    requests.await.unwrap();
    broker.await.unwrap();
}

/// MQTT-3.1.2-21: If the Server returns a Server Keep Alive on the CONNACK
/// packet, the Client MUST use that value instead of the value it sent as the
/// Keep Alive. Verify that the client overrides its keep-alive interval with
/// the server-assigned value and sends PINGREQ accordingly.
#[tokio::test]
async fn client_uses_server_keep_alive_from_connack() {
    let client_keep_alive = 60;
    let server_keep_alive = 1;
    let (listener, port) = reserve_listener().await;

    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(client_keep_alive);

    task::spawn(async move {
        let mut eventloop = EventLoop::new(options, 5);
        run(&mut eventloop, false).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::AcceptWithServerKeepAlive {
            session_saved: false,
            keep_alive_secs: server_keep_alive,
        },
    )
    .await;

    let mut count = 0;
    let mut start = Instant::now();

    for _ in 0..3 {
        let packet = broker.read_packet().await.unwrap();
        match packet {
            Packet::PingReq => {
                count += 1;
                // PINGREQ must arrive at the *server* keep-alive interval (1s),
                // not the client's original 60s interval.
                assert_keep_alive_interval(start.elapsed(), server_keep_alive);
                broker.pingresp().await;
                start = Instant::now();
            }
            packet => panic!("Expecting ping, received {packet:?}"),
        }
    }

    assert_eq!(count, 3);
}

#[tokio::test]
async fn server_keep_alive_zero_disables_keepalive_pings() {
    let client_keep_alive = 2;
    let (listener, port) = reserve_listener().await;

    let mut options = MqttOptions::new("dummy", ("127.0.0.1", port));
    options.set_keep_alive(client_keep_alive);

    task::spawn(async move {
        let mut eventloop = EventLoop::new(options, 5);
        run(&mut eventloop, false).await.unwrap();
    });

    let mut broker = TestBroker::from_listener(
        listener,
        ConnectBehavior::AcceptWithServerKeepAlive {
            session_saved: false,
            keep_alive_secs: 0,
        },
    )
    .await;

    // Wait well past the client's original keep_alive interval.
    // Server Keep Alive = 0 turns off the keep-alive mechanism,
    // so no PINGREQ should be sent.
    let packet = broker
        .read_packet_with_timeout(Duration::from_secs(4))
        .await;
    assert!(
        packet.is_none(),
        "PINGREQ should not be sent when Server Keep Alive is 0, but received {packet:?}"
    );
}

#[cfg(not(feature = "ordered-shutdown"))]
#[tokio::test]
async fn waiting_zero_capacity_senders_progress_while_network_is_readable() {
    use futures_util::FutureExt;

    let (listener, port) = reserve_listener().await;
    let mut options = MqttOptions::new("sender-first", ("127.0.0.1", port));
    options.set_keep_alive(0).set_read_batch_size(1);
    let (client, mut driver) = AsyncClient::builder(options).capacity(0).build();
    let (connected, mut broker) = tokio::join!(
        driver.poll(),
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false
            }
        )
    );
    assert_matches!(connected.unwrap(), Event::Incoming(Packet::ConnAck(_)));
    broker.publish_burst(32, QoS::AtMostOnce).await;
    assert_matches!(
        driver.poll().await.unwrap(),
        Event::Incoming(Packet::Publish(_))
    );

    // Poll each sender only once before arbitration. A readable socket
    // must not require a second sender poll to complete the handoff.
    for disconnect in [false, true] {
        let mut send = Box::pin(async {
            if disconnect {
                client.disconnect().await
            } else {
                client
                    .publish("out", vec![1], PublishOptions::new(QoS::AtMostOnce))
                    .await
            }
        });
        assert!(send.as_mut().now_or_never().is_none());
        let expected = if disconnect {
            Outgoing::Disconnect
        } else {
            Outgoing::Publish(0)
        };
        let mut sent = false;
        for _ in 0..4 {
            let event = time::timeout(PHASE_TIMEOUT, driver.poll())
                .await
                .unwrap()
                .unwrap();
            if event == Event::Outgoing(expected.clone()) {
                sent = true;
                break;
            }
            assert_matches!(event, Event::Incoming(Packet::Publish(_)));
        }
        assert!(sent, "waiting sender starved by network reads");
        send.now_or_never().expect("request was received").unwrap();
    }
}

#[cfg(not(feature = "ordered-shutdown"))]
#[tokio::test]
async fn terminal_drain_resolves_admitted_controls_and_rejects_waiting_senders() {
    use futures_util::FutureExt;

    let options = MqttOptions::new("terminal", "localhost");
    let (client, mut driver) = AsyncClient::builder(options).capacity(1).build();
    let notice = client
        .try_subscribe_tracked("admitted", QoS::AtLeastOnce)
        .unwrap();
    let waiting = client.subscribe("waiting", QoS::AtLeastOnce);
    tokio::pin!(waiting);
    assert!(waiting.as_mut().now_or_never().is_none());

    client.try_disconnect_now().unwrap();
    assert_matches!(driver.poll().await, Err(ConnectionError::RequestsDone));
    assert_matches!(
        notice.wait_async().now_or_never(),
        Some(Err(SubscribeNoticeError::Recv))
    );
    assert_matches!(
        waiting.now_or_never(),
        Some(Err(ClientError::RequestChannelDisconnected(_)))
    );
    assert_matches!(
        client.try_disconnect_now(),
        Err(ClientError::RequestChannelDisconnected(_))
    );
}

async fn assert_blocked_requests_returned(
    client: &AsyncClient,
    shutdown: impl Future<Output = ()>,
) {
    use futures_util::FutureExt;

    client.try_subscribe("admitted", QoS::AtLeastOnce).unwrap();
    client
        .try_publish("admitted", "first", PublishOptions::at_least_once())
        .unwrap();
    let subscribe = client.subscribe("waiting", QoS::AtLeastOnce);
    let publish = client.publish("waiting", "second", PublishOptions::at_least_once());
    tokio::pin!(subscribe, publish);
    assert!(subscribe.as_mut().now_or_never().is_none());
    assert!(publish.as_mut().now_or_never().is_none());

    shutdown.await;

    assert_matches!(
        subscribe.now_or_never(),
        Some(Err(ClientError::RequestChannelDisconnected(request)))
            if matches!(request.as_ref(), Request::Subscribe(s) if s.filters[0].path == "waiting")
    );
    assert_matches!(
        publish.now_or_never(),
        Some(Err(ClientError::RequestChannelDisconnected(request)))
            if matches!(request.as_ref(), Request::Publish(p) if p.topic == "waiting" && p.payload == "second")
    );
}

#[tokio::test]
async fn dropping_eventloop_returns_blocked_requests() {
    let options = MqttOptions::new("drop", "localhost");
    let (client, driver) = AsyncClient::builder(options).capacity(1).build();
    assert_blocked_requests_returned(&client, async { drop(driver) }).await;
}

#[tokio::test]
async fn graceful_disconnect_timeout_returns_blocked_requests() {
    use futures_util::FutureExt;

    let (listener, port) = reserve_listener().await;
    let options = MqttOptions::new("timeout", ("127.0.0.1", port));
    let (client, mut driver) = AsyncClient::builder(options).capacity(1).build();
    let (connected, _broker) = tokio::join!(
        driver.poll(),
        TestBroker::from_listener(
            listener,
            ConnectBehavior::Accept {
                session_saved: false
            }
        )
    );
    assert_matches!(connected.unwrap(), Event::Incoming(Packet::ConnAck(_)));

    // Leave a PUBACK outstanding so the driver waits for the graceful deadline.
    client
        .try_publish("inflight", "payload", PublishOptions::at_least_once())
        .unwrap();
    assert_matches!(
        driver.poll().await.unwrap(),
        Event::Outgoing(Outgoing::Publish(_))
    );
    time::pause();
    let timeout = Duration::from_secs(1);
    client.try_disconnect_with_timeout(timeout).unwrap();
    let disconnect = driver.poll();
    tokio::pin!(disconnect);
    assert!(disconnect.as_mut().now_or_never().is_none());

    assert_blocked_requests_returned(&client, async {
        time::advance(timeout).await;
        assert_matches!(disconnect.await, Err(ConnectionError::DisconnectTimeout));
    })
    .await;
}

#[tokio::test]
async fn flushed_graceful_disconnect_stays_terminal_after_interrupted_checkpoint() {
    for (expiry, cancel, consume_directly) in [
        (PERSISTENT_SESSION_EXPIRY, false, false),
        (PERSISTENT_SESSION_EXPIRY, true, false),
        (PERSISTENT_SESSION_EXPIRY, true, true),
        (0, false, false),
    ] {
        let (listener, port) = reserve_listener().await;
        let store = FaultSessionStore::new(None);
        let mut options = MqttOptions::new("terminal", ("127.0.0.1", port));
        options
            .set_clean_start(false)
            .set_session_expiry_interval(Some(expiry))
            .set_session_store(store.clone());
        let (client, mut driver) = AsyncClient::builder(options).build();
        let (connected, mut broker) = tokio::join!(
            driver.poll(),
            TestBroker::from_listener(
                listener,
                ConnectBehavior::Accept {
                    session_saved: false
                }
            )
        );
        assert_matches!(connected.unwrap(), Event::Incoming(Packet::ConnAck(_)));

        client.disconnect().await.unwrap();
        if cancel {
            let release = Arc::new(tokio::sync::Notify::new());
            store.state.lock().unwrap().save_release = Some(release.clone());
            assert!(futures_util::FutureExt::now_or_never(driver.poll()).is_none());
            assert_eq!(store.calls().last(), Some(&StoreOperation::Save));
            release.notify_one();
        } else {
            store.fail_next(if expiry == 0 {
                StoreOperation::Clear
            } else {
                StoreOperation::Save
            });
            assert_matches!(driver.poll().await, Err(ConnectionError::SessionStore(_)));
        }
        let diagnostics = driver.diagnostics();
        assert!(diagnostics.disconnect_complete);
        assert!(!diagnostics.connected);
        assert!(diagnostics.session.connack.is_none());
        assert_matches!(
            broker.read_packet_with_timeout(PHASE_TIMEOUT).await,
            Some(Packet::Disconnect(_))
        );
        assert_matches!(
            client.try_subscribe("late", QoS::AtMostOnce),
            Err(ClientError::RequestChannelDisconnected(_))
        );
        if cancel {
            if consume_directly {
                assert_matches!(
                    driver.state.events.pop_front(),
                    Some(Event::Outgoing(Outgoing::Disconnect))
                );
            } else {
                assert_matches!(
                    time::timeout(PHASE_TIMEOUT, driver.poll()).await.unwrap(),
                    Ok(Event::Outgoing(Outgoing::Disconnect))
                );
            }
        }
        assert_matches!(
            time::timeout(PHASE_TIMEOUT, driver.poll()).await.unwrap(),
            Err(ConnectionError::RequestsDone)
        );
    }
}
