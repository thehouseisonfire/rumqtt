use super::*;
use crate::mqttbytes::QoS;
use crate::{AsyncClient, NetworkOptions};
use futures_util::FutureExt;
use std::io::ErrorKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const QOS1_PUBLISH: &[u8] = &[0x32, 6, 0, 1, b'a', 0, 7, 0];

async fn blocked_client(
    buffered_pings: usize,
    timeout: u64,
) -> (AsyncClient, EventLoop, DuplexStream) {
    let mut options = MqttOptions::new("response-write-deadline", "localhost");
    options.set_keep_alive(1).set_read_batch_size(1);
    let (client, mut eventloop) = AsyncClient::builder(options).capacity(4).build();
    let mut network_options = NetworkOptions::new();
    network_options.set_connection_timeout(timeout);
    eventloop.options.set_network_options(network_options);
    eventloop.keepalive_timeout = Some(Box::pin(time::sleep(Duration::from_secs(1))));
    let (socket, peer) = tokio::io::duplex(8);
    let mut network = Network::new(socket, None);
    for _ in 0..4 {
        network.write(Packet::PingReq).await.unwrap();
        network.flush().await.unwrap();
    }
    for _ in 0..buffered_pings {
        network.write(Packet::PingReq).await.unwrap();
    }
    network.set_backpressure_boundary(1);
    eventloop.network = Some(network);
    (client, eventloop, peer)
}

fn assert_write_timeout(error: ConnectionError) {
    match error {
        ConnectionError::MqttState(StateError::Io(error)) => {
            assert_eq!(error.kind(), ErrorKind::TimedOut)
        }
        other => panic!("expected response write timeout, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn response_write_timeout_closes_transport_and_drains_events() {
    // A buffered frame makes feed() block; no buffered frames makes flush() block.
    for buffered in [0, 1] {
        let (client, mut eventloop, mut peer) = blocked_client(buffered, 1).await;
        peer.write_all(QOS1_PUBLISH).await.unwrap();
        let first = {
            let polling = eventloop.poll();
            tokio::pin!(polling);
            assert!(polling.as_mut().now_or_never().is_none());
            client.try_disconnect_now().unwrap();
            time::timeout(Duration::from_secs(2), polling)
                .await
                .expect("response writes must time out even with a queued disconnect")
                .unwrap()
        };
        assert!(matches!(first, Event::Incoming(Packet::Publish(publish)) if publish.pkid == 7));
        assert!(
            eventloop.network.is_none(),
            "a timed-out transport must already be closed"
        );
        assert!(!eventloop.immediate_disconnect_rx.is_empty());
        let mut bytes = [0; 8];
        peer.read_exact(&mut bytes).await.unwrap();
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert_write_timeout(eventloop.poll().await.unwrap_err());
        assert!(matches!(
            eventloop.poll().await,
            Err(ConnectionError::RequestsDone)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn response_write_timeout_uses_one_budget_for_feeding_and_flushing() {
    let (_client, mut eventloop, mut peer) = blocked_client(4, 1).await;
    peer.write_all(QOS1_PUBLISH).await.unwrap();
    let first = {
        let polling = eventloop.poll();
        tokio::pin!(polling);
        assert!(polling.as_mut().now_or_never().is_none());
        time::advance(Duration::from_millis(600)).await;
        peer.read_exact(&mut [0; 8]).await.unwrap();
        // Feeding the PUBACK flushes the buffered pings and fills the transport
        // again. The final flush must retain the original deadline.
        assert!(polling.as_mut().now_or_never().is_none());
        time::advance(Duration::from_millis(500)).await;
        polling
            .as_mut()
            .now_or_never()
            .expect("flushing must not restart the write budget")
            .unwrap()
    };
    assert!(matches!(first, Event::Incoming(Packet::Publish(_))));
    assert!(eventloop.network.is_none());
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_write_timeout(eventloop.poll().await.unwrap_err());
}

#[tokio::test(start_paused = true)]
async fn response_write_timeout_preserves_completed_publish_notices() {
    for collision in [false, true] {
        let (_client, mut eventloop, mut peer) = blocked_client(1, 1).await;
        let (tx, notice) = PublishNoticeTx::new();
        let mut publish =
            crate::mqttbytes::v5::Publish::new("tracked", QoS::AtLeastOnce, vec![1], None);
        publish.pkid = 1;
        eventloop
            .state
            .handle_outgoing_packet_with_notice(
                Request::Publish(publish.clone()),
                Some(TrackedNoticeTx::Publish(tx)),
            )
            .unwrap();
        if collision {
            eventloop
                .state
                .handle_outgoing_packet(Request::Publish(publish))
                .unwrap();
            assert!(eventloop.state.collision.is_some());
        }
        eventloop.state.events.clear();
        peer.write_all(&[0x40, 2, 0, 1]).await.unwrap();
        let first = time::timeout(Duration::from_secs(2), eventloop.poll())
            .await
            .expect("both feeding and flushing must retain collected notices")
            .unwrap();
        assert!(matches!(first, Event::Incoming(Packet::PubAck(packet)) if packet.pkid == 1));
        assert!(
            matches!(notice.wait_async().await.unwrap(), PublishResult::Qos1(packet) if packet.pkid == 1)
        );
        assert!(eventloop.network.is_none());
        if collision {
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::Publish(1))
            );
        }
        assert_write_timeout(eventloop.poll().await.unwrap_err());
    }
}

#[tokio::test(start_paused = true)]
async fn response_write_timeout_also_bounds_the_keepalive_scan() {
    let (_client, mut eventloop, mut peer) = blocked_client(1, 1).await;
    eventloop
        .state
        .handle_outgoing_packet(Request::PingReq)
        .unwrap();
    eventloop.state.events.clear();
    peer.write_all(QOS1_PUBLISH).await.unwrap();
    let first = time::timeout(Duration::from_secs(2), eventloop.handle_keepalive_ping())
        .await
        .expect("ready-frame keepalive scans must bound response writes")
        .unwrap();
    assert!(matches!(first, Event::Incoming(Packet::Publish(_))));
    assert!(eventloop.network.is_none());
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_write_timeout(eventloop.poll().await.unwrap_err());
}

#[tokio::test(start_paused = true)]
async fn response_write_timeout_accepts_the_maximum_configured_timeout() {
    let (_client, mut eventloop, mut peer) = blocked_client(1, u64::MAX).await;
    peer.read_exact(&mut [0; 8]).await.unwrap();
    peer.write_all(QOS1_PUBLISH).await.unwrap();
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::Publish(_))
    ));
    assert!(eventloop.network.is_some());
}

#[tokio::test(start_paused = true)]
async fn response_write_deadline_is_restored_when_poll_is_cancelled() {
    async fn frame(peer: &mut DuplexStream) -> Vec<u8> {
        let header = peer.read_u8().await.unwrap();
        let len = peer.read_u8().await.unwrap();
        assert!(len < 128, "test frames use a one-byte remaining length");
        let mut bytes = vec![header, len];
        bytes.resize(usize::from(len) + 2, 0);
        peer.read_exact(&mut bytes[2..]).await.unwrap();
        bytes
    }

    let (client, mut eventloop, mut peer) = blocked_client(0, 1).await;
    eventloop.keepalive_timeout = None;
    peer.write_all(QOS1_PUBLISH).await.unwrap();
    {
        let polling = eventloop.poll();
        tokio::pin!(polling);
        assert!(polling.as_mut().now_or_never().is_none());
        // The PUBACK is buffered and its flush is blocked. Cancel the poll
        // through the same selection mechanism used by connection owners.
        tokio::select! {
            biased;
            () = std::future::ready(()) => {},
            result = polling => panic!("blocked response unexpectedly completed: {result:?}"),
        }
    }
    peer.read_exact(&mut [0; 8]).await.unwrap();
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::Publish(_))
    ));
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );

    client
        .try_publish(
            "q",
            Vec::<u8>::new(),
            crate::PublishOptions::new(QoS::AtMostOnce),
        )
        .unwrap();
    let (event, (ack, request)) = time::timeout(Duration::from_secs(1), async {
        tokio::join!(eventloop.poll(), async {
            let ack = frame(&mut peer).await;
            let request = frame(&mut peer).await;
            (ack, request)
        })
    })
    .await
    .expect("a request must flush successfully after the cancelled response");
    assert_eq!(event.unwrap(), Event::Outgoing(Outgoing::Publish(0)));
    assert_eq!(ack, [0x40, 2, 0, 7]);
    assert_eq!(request[0], 0x30);

    // Fill the transport again and leave a frame buffered. A later request
    // must wait for backpressure to clear rather than use the expired deadline.
    let network = eventloop.network.as_mut().unwrap();
    for _ in 0..4 {
        network.write(Packet::PingReq).await.unwrap();
        network.flush().await.unwrap();
    }
    network.write(Packet::PingReq).await.unwrap();
    time::advance(Duration::from_secs(2)).await;
    client
        .try_publish(
            "later",
            Vec::<u8>::new(),
            crate::PublishOptions::new(QoS::AtMostOnce),
        )
        .unwrap();
    let (event, (buffered, request)) = {
        let polling = eventloop.poll();
        tokio::pin!(polling);
        assert!(
            polling.as_mut().now_or_never().is_none(),
            "a cancelled response deadline must not fail a later request"
        );
        time::timeout(Duration::from_secs(1), async {
            tokio::join!(polling, async {
                peer.read_exact(&mut [0; 8]).await.unwrap();
                let buffered = frame(&mut peer).await;
                let request = frame(&mut peer).await;
                (buffered, request)
            })
        })
        .await
        .expect("the later request must finish once backpressure clears")
    };
    assert_eq!(event.unwrap(), Event::Outgoing(Outgoing::Publish(0)));
    assert_eq!(buffered, [0xc0, 0]);
    assert_eq!(request[0], 0x30);
    assert_eq!(&request[4..9], b"later");
    assert!(eventloop.network.is_some());
}

#[tokio::test(start_paused = true)]
async fn keepalive_scan_deadline_bounds_a_graceful_disconnect_read() {
    for timeout in [
        None,
        Some(Duration::from_millis(500)),
        Some(Duration::from_secs(2)),
    ] {
        let (_client, mut eventloop, _peer) = blocked_client(0, 10).await;
        eventloop
            .state
            .handle_outgoing_packet(Request::PingReq)
            .unwrap();
        eventloop.state.events.clear();
        eventloop.keepalive_scan_deadline = Some(Instant::now() + Duration::from_secs(1));
        eventloop.pending_disconnect = Some(PendingDisconnect::new(
            crate::Disconnect::new(crate::mqttbytes::v5::DisconnectReasonCode::NormalDisconnection),
            timeout,
        ));
        let error = time::timeout(Duration::from_secs(3), eventloop.poll_disconnect_drain())
            .await
            .expect("disconnect draining must retain the active keepalive scan deadline")
            .unwrap_err();
        if timeout == Some(Duration::from_millis(500)) {
            assert!(matches!(error, ConnectionError::DisconnectTimeout));
        } else {
            assert!(matches!(
                error,
                ConnectionError::MqttState(StateError::AwaitPingResp)
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn keepalive_scan_deadline_bounds_ordinary_response_writes() {
    let (_client, mut eventloop, mut peer) = blocked_client(0, 10).await;
    eventloop
        .state
        .handle_outgoing_packet(Request::PingReq)
        .unwrap();
    eventloop.state.events.clear();
    eventloop.keepalive_scan_deadline = Some(Instant::now() + Duration::from_secs(1));
    peer.write_all(QOS1_PUBLISH).await.unwrap();
    let first = eventloop.network.as_mut().unwrap().read_frame().await;
    let event = time::timeout(Duration::from_secs(2), eventloop.handle_network_read(first))
        .await
        .expect("ordinary reads must not renew an active keepalive response budget")
        .unwrap();
    assert!(matches!(event, Event::Incoming(Packet::Publish(_))));
    assert!(eventloop.network.is_none());
    assert!(eventloop.keepalive_scan_deadline.is_none());
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_write_timeout(eventloop.poll().await.unwrap_err());
}
