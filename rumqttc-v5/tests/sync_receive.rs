use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rumqttc::{Client, Connection, Event, Incoming, MqttOptions, Outgoing};
use rumqttc::{RecvTimeoutError, TryRecvError};

const SHORT_WAIT: Duration = Duration::from_millis(2);
const DEADLINE: Duration = Duration::from_secs(5);

const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];
const PUBLISH: &[u8] = &[0x30, 5, 0, 1, b't', 0, b'x'];

#[cfg(not(feature = "websocket"))]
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
