use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use rumqttc::{Client, Connection, Event, Incoming, MqttOptions, Outgoing, PublishOptions};
use rumqttc::{QoS, RecvTimeoutError};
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

fn read_connect(listener: &TcpListener, connection: &mut Connection) -> TcpStream {
    let deadline = Instant::now() + DEADLINE;
    let mut peer = None;
    let mut packet = Vec::new();
    loop {
        assert_timeout(connection);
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

    let mut broker = read_connect(&listener, &mut connection);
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
    let mut broker = read_connect(&listener, &mut connection);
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
    let (send, accept) = mpsc::channel();
    let mut options = MqttOptions::new("sync-test", "localhost");
    options.set_keep_alive(0);
    options.set_socket_connector(move |_, _| {
        let (socket, peer) = tokio::io::duplex(64);
        send.send(peer).unwrap();
        async move { Ok(socket) }
    });
    let (client, mut connection) = Client::builder(options).build();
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

    let payload = vec![b'x'; 128];
    client
        .try_publish("t", payload.clone(), PublishOptions::new(QoS::AtMostOnce))
        .unwrap();
    for _ in 0..3 {
        assert_timeout(&mut connection);
    }
    assert!(connection.eventloop().is_none());

    bytes.clear();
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
