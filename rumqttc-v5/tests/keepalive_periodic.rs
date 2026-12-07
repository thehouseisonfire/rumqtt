use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use rumqttc::mqttbytes::v5::Packet;
use rumqttc::{
    AsyncClient, ConnectionError, Event, EventLoop, MqttOptions, Outgoing, PublishOptions, QoS,
    StateError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];
const QOS1_PUBLISH: &[u8] = &[0x32, 6, 0, 1, b'a', 0, 7, 0];

async fn read_packet(peer: &mut DuplexStream) -> Vec<u8> {
    let header = peer.read_u8().await.unwrap();
    let len = peer.read_u8().await.unwrap();
    assert!(len < 128, "test packets use a one-byte remaining length");
    let mut bytes = vec![header, len];
    bytes.resize(usize::from(len) + 2, 0);
    peer.read_exact(&mut bytes[2..]).await.unwrap();
    bytes
}

async fn connected(
    keep_alive: u16,
    connacks: &[&[u8]],
) -> (AsyncClient, EventLoop, VecDeque<DuplexStream>) {
    let mut sockets = VecDeque::new();
    let mut peers = VecDeque::new();
    for connack in connacks {
        let (socket, mut peer) = tokio::io::duplex(4096);
        peer.write_all(connack).await.unwrap();
        sockets.push_back(socket);
        peers.push_back(peer);
    }
    let sockets = Arc::new(Mutex::new(sockets));
    let mut options = MqttOptions::new("periodic-ping", "localhost");
    options.set_keep_alive(keep_alive).set_read_batch_size(1);
    options.set_socket_connector(move |_, _| {
        let socket = sockets.lock().unwrap().pop_front().unwrap();
        async move { Ok::<_, std::io::Error>(socket) }
    });
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::ConnAck(_))
    ));
    assert_eq!(read_packet(peers.front_mut().unwrap()).await[0], 0x10);
    (client, eventloop, peers)
}

async fn publish(client: &AsyncClient, eventloop: &mut EventLoop, peer: &mut DuplexStream) {
    client
        .publish("probe", [1u8], PublishOptions::new(QoS::AtMostOnce))
        .await
        .unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::Publish(0))
    );
    assert_eq!(read_packet(peer).await[0], 0x30);
}

async fn ping(eventloop: &mut EventLoop, peer: &mut DuplexStream) {
    let deadline = tokio::time::Instant::now();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PingReq)
    );
    assert_eq!(read_packet(peer).await, [0xc0, 0]);
    assert_eq!(
        tokio::time::Instant::now(),
        deadline,
        "PINGREQ was delayed past its deadline"
    );
}

async fn missing_pingresp(eventloop: &mut EventLoop) {
    let deadline = tokio::time::Instant::now();
    assert!(matches!(
        eventloop.poll().await,
        Err(ConnectionError::MqttState(StateError::AwaitPingResp))
    ));
    assert_eq!(
        tokio::time::Instant::now(),
        deadline,
        "missing PINGRESP was detected after its deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn qos0_traffic_cannot_hide_a_dead_connection() {
    let (client, mut eventloop, mut peers) = connected(30, &[CONNACK]).await;
    let peer = peers.front_mut().unwrap();
    // The peer accepts writes but sends no MQTT responses, FIN or RST.
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(10)).await;
        publish(&client, &mut eventloop, peer).await;
    }
    assert!(eventloop.poll().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(10)).await;
    ping(&mut eventloop, peer).await;
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(10)).await;
        publish(&client, &mut eventloop, peer).await;
    }
    tokio::time::advance(Duration::from_secs(10)).await;
    // Keep a request ready at expiry as well: fair arbitration must still reach the timer.
    client
        .publish("probe", [1u8], PublishOptions::new(QoS::AtMostOnce))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now();
    for _ in 0..8 {
        match eventloop.poll().await {
            Err(ConnectionError::MqttState(StateError::AwaitPingResp)) => {
                assert_eq!(
                    tokio::time::Instant::now(),
                    deadline,
                    "outgoing traffic extended the response deadline"
                );
                return;
            }
            Ok(Event::Outgoing(Outgoing::Publish(0))) => {
                read_packet(peer).await;
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }
    panic!("outgoing traffic postponed the ping-response timeout");
}

#[tokio::test(start_paused = true)]
async fn periodic_pings_continue_during_qos0_traffic_and_delayed_responses() {
    let (client, mut eventloop, mut peers) = connected(30, &[CONNACK]).await;
    let peer = peers.front_mut().unwrap();
    for second in 1..=120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        if second % 30 == 0 {
            ping(&mut eventloop, peer).await;
        } else if second > 30 && second % 30 == 5 {
            peer.write_all(&[0xd0, 0]).await.unwrap();
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::PingResp)
            );
        } else if second % 10 == 0 {
            publish(&client, &mut eventloop, peer).await;
        }
        // Neither a publish nor a delayed PINGRESP changes the periodic deadline.
        assert!(eventloop.poll().now_or_never().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_acknowledgments_cannot_postpone_pings_or_response_timeout() {
    let (_client, mut eventloop, mut peers) = connected(3, &[CONNACK]).await;
    let peer = peers.front_mut().unwrap();
    for interval in 0..2 {
        tokio::time::advance(Duration::from_millis(500)).await;
        for packet in 0..3 {
            if packet != 0 {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            peer.write_all(QOS1_PUBLISH).await.unwrap();
            assert!(matches!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::Publish(_))
            ));
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::PubAck(7))
            );
            assert_eq!(read_packet(peer).await, [0x40, 2, 0, 7]);
        }
        tokio::time::advance(Duration::from_millis(500)).await;
        if interval == 0 {
            ping(&mut eventloop, peer).await;
        } else {
            missing_pingresp(&mut eventloop).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn zero_keep_alive_disables_periodic_pings() {
    let (client, mut eventloop, mut peers) = connected(0, &[CONNACK]).await;
    tokio::time::advance(Duration::from_secs(10_000)).await;
    publish(&client, &mut eventloop, peers.front_mut().unwrap()).await;
    assert!(eventloop.poll().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn reconnect_uses_each_server_keep_alive_or_the_configured_interval() {
    let short: &[u8] = &[0x20, 6, 0, 0, 3, 0x13, 0, 3];
    let disabled: &[u8] = &[0x20, 6, 0, 0, 3, 0x13, 0, 0];
    let (_client, mut eventloop, mut peers) = connected(30, &[short, disabled, CONNACK]).await;
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(eventloop.poll().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    ping(&mut eventloop, peers.front_mut().unwrap()).await;
    tokio::time::advance(Duration::from_secs(3)).await;
    missing_pingresp(&mut eventloop).await;
    peers.pop_front();
    tokio::time::advance(Duration::from_secs(100)).await;
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::ConnAck(_))
    ));
    assert_eq!(read_packet(peers.front_mut().unwrap()).await[0], 0x10);
    tokio::time::advance(Duration::from_secs(300)).await;
    assert!(eventloop.poll().now_or_never().is_none());
    peers.pop_front();
    assert!(matches!(
        eventloop.poll().await,
        Err(ConnectionError::MqttState(StateError::ConnectionAborted))
    ));
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::ConnAck(_))
    ));
    let peer = peers.front_mut().unwrap();
    assert_eq!(read_packet(peer).await[0], 0x10);
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(eventloop.poll().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    ping(&mut eventloop, peer).await;
}

async fn queue_control(client: &AsyncClient, subscribe: bool) {
    if subscribe {
        client.subscribe("probe", QoS::AtMostOnce).await.unwrap();
    } else {
        client.unsubscribe("probe").await.unwrap();
    }
}

async fn assert_control(event: Event, peer: &mut DuplexStream, subscribe: bool) {
    match event {
        Event::Outgoing(Outgoing::Subscribe(_)) if subscribe => {
            assert_eq!(read_packet(peer).await[0], 0x82);
        }
        Event::Outgoing(Outgoing::Unsubscribe(_)) if !subscribe => {
            assert_eq!(read_packet(peer).await[0], 0xa2);
        }
        event => panic!("unexpected event during control traffic: {event:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn control_traffic_cannot_suppress_periodic_pings() {
    for subscribe in [false, true] {
        let (client, mut eventloop, mut peers) = connected(3, &[CONNACK]).await;
        let peer = peers.front_mut().unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        let deadline = tokio::time::Instant::now();
        let mut sent_ping = false;
        // Keep the control channel ready on every arbitration turn. A probe must
        // win after bounded work, without needing an idle channel or later time.
        for _ in 0..16 {
            queue_control(&client, subscribe).await;
            let event = eventloop.poll().await.unwrap();
            if event == Event::Outgoing(Outgoing::PingReq) {
                assert_eq!(read_packet(peer).await, [0xc0, 0]);
                sent_ping = true;
                break;
            }
            assert_control(event, peer, subscribe).await;
        }
        assert!(
            sent_ping,
            "control traffic suppressed the expired keepalive"
        );
        assert_eq!(tokio::time::Instant::now(), deadline);
    }
}

#[tokio::test(start_paused = true)]
async fn control_traffic_cannot_hide_missing_pingresp() {
    for subscribe in [false, true] {
        let (client, mut eventloop, mut peers) = connected(3, &[CONNACK]).await;
        let peer = peers.front_mut().unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        ping(&mut eventloop, peer).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        let deadline = tokio::time::Instant::now();
        let mut timed_out = false;
        for _ in 0..16 {
            queue_control(&client, subscribe).await;
            match eventloop.poll().await {
                Err(ConnectionError::MqttState(StateError::AwaitPingResp)) => {
                    timed_out = true;
                    break;
                }
                Ok(event) => assert_control(event, peer, subscribe).await,
                Err(error) => panic!("unexpected connection error: {error:?}"),
            }
        }
        assert!(timed_out, "control traffic hid a missing PINGRESP");
        assert_eq!(tokio::time::Instant::now(), deadline);
    }
}

#[tokio::test(start_paused = true)]
async fn ready_pingresp_survives_expired_timer_during_control_flood() {
    for subscribe in [false, true] {
        let (client, mut eventloop, mut peers) = connected(3, &[CONNACK]).await;
        let peer = peers.front_mut().unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        ping(&mut eventloop, peer).await;
        peer.write_all(&[0xd0, 0]).await.unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        let deadline = tokio::time::Instant::now();
        let mut received_response = false;
        for _ in 0..16 {
            queue_control(&client, subscribe).await;
            let event = eventloop.poll().await.unwrap();
            if event == Event::Incoming(Packet::PingResp) {
                received_response = true;
                break;
            }
            assert_control(event, peer, subscribe).await;
        }
        assert!(
            received_response,
            "control traffic starved a ready PINGRESP"
        );
        assert!(!eventloop.state.await_pingresp());
        assert_eq!(tokio::time::Instant::now(), deadline);
    }
}

#[tokio::test(start_paused = true)]
async fn immediate_disconnect_preempts_control_flood_and_expired_keepalive() {
    let (client, mut eventloop, mut peers) = connected(3, &[CONNACK]).await;
    let peer = peers.front_mut().unwrap();
    // Exercise urgent disconnect after sustained control traffic has spent the
    // ordinary request budget, with another control and an expired timer ready.
    for _ in 0..16 {
        queue_control(&client, false).await;
        let event = eventloop.poll().await.unwrap();
        assert_control(event, peer, false).await;
    }
    tokio::time::advance(Duration::from_secs(3)).await;
    queue_control(&client, false).await;
    client.disconnect_now().await.unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::Disconnect)
    );
    assert_eq!(read_packet(peer).await[0], 0xe0);
}
