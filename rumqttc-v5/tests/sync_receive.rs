use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use rumqttc::{Client, Connection, Event, Incoming, MqttOptions, Outgoing, PublishOptions};
use rumqttc::{ClientError, PublishResult, Request};
use rumqttc::{QoS, RecvTimeoutError, TryRecvError};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const SHORT_WAIT: Duration = Duration::from_millis(2);
const DEADLINE: Duration = Duration::from_secs(5);

const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];
const PUBLISH: &[u8] = &[0x30, 5, 0, 1, b't', 0, b'x'];

#[cfg(not(any(feature = "ordered-shutdown", feature = "websocket")))]
#[test]
fn connection_is_sync() {
    fn assert_sync<T: Sync>() {}
    assert_sync::<Connection>();
}

fn assert_timeout(connection: &mut Connection) {
    assert!(matches!(
        connection.recv_timeout(SHORT_WAIT),
        Err(RecvTimeoutError::Timeout { duration }) if duration == SHORT_WAIT
    ));
}

fn read_connect(listener: &TcpListener, mut drive: impl FnMut()) -> TcpStream {
    let deadline = Instant::now() + DEADLINE;
    let mut peer = None;
    let mut packet = Vec::new();
    loop {
        drive();
        assert!(Instant::now() < deadline, "broker never received CONNECT");
        if peer.is_none() {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(true).unwrap();
                    peer = Some(socket);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => panic!("accept failed: {error}"),
            }
        }
        let socket = peer.as_mut().unwrap();
        let mut bytes = [0_u8; 128];
        match socket.read(&mut bytes) {
            Ok(0) => panic!("client closed its first socket while waiting for CONNACK"),
            Ok(read) => packet.extend_from_slice(&bytes[..read]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => panic!("socket read failed: {error}"),
        }
        if packet.len() >= 2 && packet.len() == 2 + usize::from(packet[1]) {
            assert_eq!(packet[0], 0x10);
            socket.set_nonblocking(false).unwrap();
            return peer.unwrap();
        }
    }
}

fn try_recv_until_ready(connection: &mut Connection) -> Event {
    let deadline = Instant::now() + DEADLINE;
    loop {
        match connection.try_recv() {
            Ok(event) => return event.unwrap(),
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "no event arrived");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("unexpected receive error: {error}"),
        }
    }
}

#[test]
fn try_recv_drives_the_original_handshake_and_keepalive_timer() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut options = MqttOptions::new(
        "try-recv-test",
        ("127.0.0.1", listener.local_addr().unwrap().port()),
    );
    options.set_keep_alive(1);
    let (_client, mut connection) = Client::builder(options).build();

    let mut broker = read_connect(&listener, || {
        assert!(matches!(connection.try_recv(), Err(TryRecvError::Empty)));
        thread::sleep(Duration::from_millis(1));
    });
    // The broker withholds CONNACK while calls continue to return Empty.
    for _ in 0..3 {
        assert!(matches!(connection.try_recv(), Err(TryRecvError::Empty)));
    }
    assert!(connection.eventloop().is_none());

    broker.write_all(CONNACK).unwrap();
    assert!(matches!(
        try_recv_until_ready(&mut connection),
        Event::Incoming(Incoming::ConnAck(_))
    ));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(matches!(
        try_recv_until_ready(&mut connection),
        Event::Outgoing(Outgoing::PingReq)
    ));
    broker.write_all(&[0xd0]).unwrap();
    assert!(matches!(connection.try_recv(), Err(TryRecvError::Empty)));
    broker.write_all(&[0]).unwrap();
    assert!(matches!(
        connection.recv_timeout(DEADLINE).unwrap().unwrap(),
        Event::Incoming(Incoming::PingResp)
    ));
}

#[test]
fn timeouts_resume_the_handshake_and_iterator_and_preserve_the_live_runtime() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut options = MqttOptions::new(
        "sync-test",
        ("127.0.0.1", listener.local_addr().unwrap().port()),
    );
    options.set_keep_alive(0);
    let (_client, mut connection) = Client::builder(options).build();
    assert!(connection.eventloop().is_some());

    let mut broker = read_connect(&listener, || assert_timeout(&mut connection));
    for _ in 0..3 {
        assert_timeout(&mut connection);
    }
    assert!(connection.eventloop().is_none());
    assert!(connection.eventloop_mut().is_none());
    let mut connection = match connection.try_into_parts() {
        Ok(_) => panic!("extracted an event loop with a pending poll"),
        Err(connection) => connection,
    };

    broker.write_all(CONNACK).unwrap();
    let event = connection.recv_timeout(DEADLINE).unwrap().unwrap();
    assert!(matches!(event, Event::Incoming(Incoming::ConnAck(_))));
    assert!(connection.eventloop().unwrap().diagnostics().connected);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    broker.write_all(&PUBLISH[..2]).unwrap();
    assert_timeout(&mut connection);
    broker.write_all(&PUBLISH[2..]).unwrap();
    // EOF bounds the blocking iteration even if the publish is lost.
    broker.shutdown(Shutdown::Write).unwrap();
    let event = connection.iter().next().unwrap().unwrap();
    assert!(matches!(
        event,
        Event::Incoming(Incoming::Publish(publish)) if publish.payload.as_ref() == b"x"
    ));
    assert!(connection.eventloop_mut().is_some());

    drop(broker);
    assert!(connection.recv_timeout(DEADLINE).unwrap().is_err());
    assert!(!connection.eventloop().unwrap().diagnostics().connected);
    let mut broker = read_connect(&listener, || assert_timeout(&mut connection));
    broker.write_all(CONNACK).unwrap();
    let event = connection.recv_timeout(DEADLINE).unwrap().unwrap();
    assert!(matches!(event, Event::Incoming(Incoming::ConnAck(_))));

    let Ok((mut eventloop, runtime)) = connection.try_into_parts() else {
        panic!("could not extract a connection between polls");
    };
    broker.write_all(PUBLISH).unwrap();
    let event = runtime
        .block_on(async { tokio::time::timeout(DEADLINE, eventloop.poll()).await })
        .unwrap()
        .unwrap();
    assert!(matches!(
        event,
        Event::Incoming(Incoming::Publish(publish)) if publish.payload.as_ref() == b"x"
    ));
}

fn read_available(peer: &mut DuplexStream, bytes: &mut Vec<u8>) {
    let mut chunk = [0_u8; 128];
    while let Some(result) = peer.read(&mut chunk).now_or_never() {
        let size = result.unwrap();
        assert!(size > 0, "client closed its transport");
        bytes.extend_from_slice(&chunk[..size]);
    }
}

#[test]
fn timeouts_keep_a_blocked_publish_pending_until_it_is_flushed() {
    let (options, accept) = tracked_options();
    let (client, mut connection) = Client::builder(options).build();
    let mut peer = finish_handshake(&mut connection, &accept, CONNACK);

    let payload = vec![b'x'; 128];
    let notice = client
        .try_publish_tracked("t", payload.clone(), PublishOptions::new(QoS::AtMostOnce))
        .unwrap();
    let (completed, completion) = mpsc::channel();
    let observer = thread::spawn(move || completed.send(notice.wait()).unwrap());
    for _ in 0..3 {
        assert_timeout(&mut connection);
    }
    assert!(connection.eventloop().is_none());

    assert!(matches!(
        completion.recv_timeout(SHORT_WAIT),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let mut bytes = Vec::new();
    let deadline = Instant::now() + DEADLINE;
    let event = loop {
        assert!(Instant::now() < deadline, "publish did not finish");
        read_available(&mut peer, &mut bytes);
        match connection.recv_timeout(SHORT_WAIT) {
            Ok(result) => break result.unwrap(),
            Err(RecvTimeoutError::Timeout { .. }) => {}
            Err(error) => panic!("unexpected receive error: {error}"),
        }
    };
    assert!(matches!(event, Event::Outgoing(Outgoing::Publish(0))));
    read_available(&mut peer, &mut bytes);
    assert_eq!(
        bytes,
        [&[0x30, 0x84, 1, 0, 1, b't', 0][..], &payload].concat()
    );
    assert!(connection.eventloop().is_some());
    assert_eq!(
        completion.recv_timeout(DEADLINE).unwrap(),
        Ok(PublishResult::Qos0Flushed)
    );
    observer.join().unwrap();
}

fn tracked_options() -> (MqttOptions, mpsc::Receiver<DuplexStream>) {
    let (send, accept) = mpsc::channel();
    let mut options = MqttOptions::new("sync-tracked-test", "localhost");
    options.set_keep_alive(0);
    options.set_socket_connector(move |_, _| {
        let (socket, peer) = tokio::io::duplex(64);
        send.send(peer).unwrap();
        async move { Ok(socket) }
    });
    (options, accept)
}

fn finish_handshake(
    connection: &mut Connection,
    accept: &mpsc::Receiver<DuplexStream>,
    connack: &[u8],
) -> DuplexStream {
    assert_timeout(connection);
    let mut peer = accept.try_recv().unwrap();
    let mut bytes = Vec::new();
    read_available(&mut peer, &mut bytes);
    assert_eq!(bytes[0], 0x10);
    send_packet(&mut peer, connack);
    assert!(matches!(
        connection.recv_timeout(DEADLINE).unwrap().unwrap(),
        Event::Incoming(Incoming::ConnAck(_))
    ));
    peer
}

fn send_packet(peer: &mut DuplexStream, bytes: &[u8]) {
    peer.write_all(bytes).now_or_never().unwrap().unwrap();
}

fn next_publish_id(connection: &mut Connection) -> u16 {
    match connection.recv_timeout(DEADLINE).unwrap().unwrap() {
        Event::Outgoing(Outgoing::Publish(pkid)) => pkid,
        event => panic!("expected outgoing PUBLISH, got {event:?}"),
    }
}

fn acknowledge_publish(connection: &mut Connection, peer: &mut DuplexStream, pkid: u16) {
    let [msb, lsb] = pkid.to_be_bytes();
    send_packet(peer, &[0x40, 2, msb, lsb]);
    assert!(matches!(
        connection.recv_timeout(DEADLINE).unwrap().unwrap(),
        Event::Incoming(Incoming::PubAck(ack)) if ack.pkid == pkid
    ));
}

#[test]
fn tracked_publish_admission_applies_backpressure_then_returns_before_ack() {
    let (options, accept) = tracked_options();
    let (client, mut connection) = Client::builder(options).capacity(1).build();
    let mut peer = finish_handshake(&mut connection, &accept, CONNACK);

    let first = client
        .try_publish_tracked("t", "first", PublishOptions::at_least_once())
        .unwrap();
    assert!(matches!(
        client.try_publish_tracked("t", "full", PublishOptions::at_least_once()),
        Err(ClientError::RequestChannelFull(request))
            if matches!(request.as_ref(), Request::Publish(publish) if publish.payload.as_ref() == b"full")
    ));

    let (admitted, admission) = mpsc::channel();
    let producer = thread::spawn(move || {
        admitted
            .send(client.publish_tracked("t", "second", PublishOptions::new(QoS::ExactlyOnce)))
            .unwrap();
    });
    assert!(matches!(
        admission.recv_timeout(SHORT_WAIT),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let first_pkid = next_publish_id(&mut connection);
    let second = admission.recv_timeout(DEADLINE).unwrap().unwrap();
    let second_pkid = next_publish_id(&mut connection);
    producer.join().unwrap();

    acknowledge_publish(&mut connection, &mut peer, first_pkid);

    let [msb, lsb] = second_pkid.to_be_bytes();
    send_packet(&mut peer, &[0x50, 4, msb, lsb, 0x87, 0]);
    assert!(matches!(
        connection.recv_timeout(DEADLINE).unwrap().unwrap(),
        Event::Incoming(Incoming::PubRec(rec))
            if rec.pkid == second_pkid && rec.reason == rumqttc::PubRecReason::NotAuthorized
    ));

    drop(connection);
    assert!(matches!(first.wait(), Ok(PublishResult::Qos1(ack)) if ack.pkid == first_pkid));
    assert_eq!(
        second.wait_completion(),
        Err(rumqttc::PublishNoticeError::V5PubRec(
            rumqttc::PubRecReason::NotAuthorized
        ))
    );
}

#[test]
fn tracked_publish_notice_survives_a_resumed_connection() {
    let (mut options, accept) = tracked_options();
    options
        .set_clean_start(false)
        .set_session_expiry_interval(Some(60));
    let (client, mut connection) = Client::builder(options).build();
    let mut peer = finish_handshake(&mut connection, &accept, CONNACK);

    let notice = client
        .publish_tracked("t", "replay", PublishOptions::at_least_once())
        .unwrap();
    let pkid = next_publish_id(&mut connection);
    let mut bytes = Vec::new();
    read_available(&mut peer, &mut bytes);
    assert_eq!(bytes[0], 0x32);

    drop(peer);
    assert!(connection.recv_timeout(DEADLINE).unwrap().is_err());
    let mut peer = finish_handshake(&mut connection, &accept, &[0x20, 3, 1, 0, 0]);
    assert_eq!(next_publish_id(&mut connection), pkid);
    bytes.clear();
    read_available(&mut peer, &mut bytes);
    assert_eq!(bytes[0], 0x3a);

    acknowledge_publish(&mut connection, &mut peer, pkid);
    drop(connection);
    assert!(matches!(notice.wait(), Ok(PublishResult::Qos1(ack)) if ack.pkid == pkid));
}

#[test]
fn tracked_publish_surfaces_validation_and_tracking_errors_for_raw_senders() {
    let (sender, receiver) = flume::bounded(1);
    let client = Client::from_sender(sender);
    for publish in [Client::publish_tracked, Client::try_publish_tracked] {
        assert!(matches!(
            publish(&client, "bad/+", "payload", PublishOptions::at_least_once()),
            Err(ClientError::InvalidRequest(_))
        ));
        assert!(matches!(
            publish(&client, "valid", "payload", PublishOptions::at_least_once()),
            Err(ClientError::TrackingUnavailable)
        ));
    }
    assert!(receiver.is_empty());

    let (client, connection) = Client::builder(MqttOptions::new("closed", "localhost")).build();
    drop(connection);
    for publish in [Client::publish_tracked, Client::try_publish_tracked] {
        assert!(matches!(
            publish(&client, "valid", "payload", PublishOptions::at_least_once()),
            Err(ClientError::RequestChannelDisconnected(request))
                if matches!(request.as_ref(), Request::Publish(publish) if publish.payload.as_ref() == b"payload")
        ));
    }
}

#[test]
fn tracked_publish_propagates_pending_negotiated_capabilities() {
    let (client, _connection) = Client::builder(MqttOptions::new("strict", "localhost"))
        .publish_admission_policy(rumqttc::PublishAdmissionPolicy::RequireNegotiatedCapabilities)
        .build();
    for publish in [Client::publish_tracked, Client::try_publish_tracked] {
        assert!(matches!(
            publish(&client, "t", "payload", PublishOptions::at_least_once()),
            Err(ClientError::PublishAdmissionPending { request, .. })
                if matches!(request.as_ref(), Request::Publish(publish) if publish.payload.as_ref() == b"payload")
        ));
    }
}

#[cfg(feature = "bounded-publish")]
#[test]
fn blocking_tracked_publish_waits_for_budget_after_the_prior_notice_is_dropped() {
    use rumqttc::{PublishBudgetError, PublishBudgetLimits};

    let (options, accept) = tracked_options();
    let (client, mut connection) = Client::builder(options)
        .capacity(2)
        .publish_budget(PublishBudgetLimits {
            max_outstanding: 1,
            max_bytes: 64,
        })
        .build();
    let mut peer = finish_handshake(&mut connection, &accept, CONNACK);

    let first = client
        .publish_tracked("t", "first", PublishOptions::at_least_once())
        .unwrap();
    drop(first);
    let pkid = next_publish_id(&mut connection);
    let snapshot = client.publish_budget_snapshot().unwrap();
    assert_eq!((snapshot.outstanding, snapshot.retained_bytes), (1, 6));
    assert!(matches!(
        client.try_publish_tracked("t", "second", PublishOptions::at_least_once()),
        Err(ClientError::PublishBudget {
            reason: PublishBudgetError::CountExhausted,
            ..
        })
    ));
    assert!(matches!(
        client.publish_tracked("t", [0; 64], PublishOptions::at_least_once()),
        Err(ClientError::PublishBudget {
            reason: PublishBudgetError::TooLarge,
            ..
        })
    ));

    let (admitted, admission) = mpsc::channel();
    let waiting_client = client.clone();
    let producer = thread::spawn(move || {
        admitted
            .send(waiting_client.publish_tracked("t", "second", PublishOptions::at_least_once()))
            .unwrap();
    });
    assert!(matches!(
        admission.recv_timeout(SHORT_WAIT),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));

    acknowledge_publish(&mut connection, &mut peer, pkid);
    let second = admission.recv_timeout(DEADLINE).unwrap().unwrap();
    producer.join().unwrap();
    let second_pkid = next_publish_id(&mut connection);
    acknowledge_publish(&mut connection, &mut peer, second_pkid);
    let snapshot = client.publish_budget_snapshot().unwrap();
    assert_eq!((snapshot.outstanding, snapshot.retained_bytes), (0, 0));
    drop(connection);
    second.wait_completion().unwrap();
}

#[test]
fn timed_receives_drive_keepalive_without_resetting_the_pending_read() {
    let (send, accept) = mpsc::channel();
    let mut options = MqttOptions::new("sync-test", "localhost");
    options.set_keep_alive(1);
    options.set_socket_connector(move |_, _| {
        tokio::time::pause();
        let (socket, peer) = tokio::io::duplex(64);
        send.send(peer).unwrap();
        async move { Ok(socket) }
    });
    let (_client, mut connection) = Client::builder(options).build();
    assert_timeout(&mut connection);
    let mut peer = accept.try_recv().unwrap();
    let mut bytes = Vec::new();
    read_available(&mut peer, &mut bytes);
    assert_eq!(bytes[0], 0x10);
    peer.write_all(CONNACK).now_or_never().unwrap().unwrap();
    assert!(matches!(
        connection.recv().unwrap().unwrap(),
        Event::Incoming(Incoming::ConnAck(_))
    ));

    assert_timeout(&mut connection);
    let event = connection.recv_timeout(DEADLINE).unwrap().unwrap();
    assert!(matches!(event, Event::Outgoing(Outgoing::PingReq)));
    bytes.clear();
    read_available(&mut peer, &mut bytes);
    assert_eq!(bytes, [0xc0, 0]);
    peer.write_all(&[0xd0, 0]).now_or_never().unwrap().unwrap();
    let event = connection.recv_timeout(DEADLINE).unwrap().unwrap();
    assert!(matches!(event, Event::Incoming(Incoming::PingResp)));
}
