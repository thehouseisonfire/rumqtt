use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use rumqttc::{AckMode, AsyncClient, Event, EventLoop, MqttOptions, Outgoing, Packet};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::timeout;

const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];
const QOS0: &[u8] = &[0x30, 4, 0, 1, b'q', 0];
const ORIGINAL: &[u8] = &[0x32, 7, 0, 1, b'a', 0, 7, 0, b'o'];
const FRESH: &[u8] = &[0x32, 7, 0, 1, b'a', 0, 7, 0, b'n'];

fn manual_ack_options(read_batch_size: usize) -> MqttOptions {
    let mut options = MqttOptions::new("manual-ack-queue", "localhost");
    options
        .set_read_batch_size(read_batch_size)
        .set_ack_mode(AckMode::Manual)
        .set_clean_start(false)
        .set_session_expiry_interval(Some(60));
    options
}

fn manual_ack_client(
    read_batch_size: usize,
    sockets: impl IntoIterator<Item = DuplexStream>,
) -> (AsyncClient, EventLoop) {
    let sockets = Mutex::new(sockets.into_iter().collect::<VecDeque<_>>());
    let mut options = manual_ack_options(read_batch_size);
    options.set_socket_connector(move |_, _| {
        let socket = sockets.lock().unwrap().pop_front().unwrap();
        async move { Ok(socket) }
    });
    AsyncClient::builder(options).capacity(1).build()
}

async fn handshake(eventloop: &mut EventLoop, peer: &mut DuplexStream, session_present: bool) {
    let mut connack = CONNACK.to_vec();
    connack[2] = u8::from(session_present);
    peer.write_all(&connack).await.unwrap();
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::ConnAck(connack)) if connack.session_present == session_present
    ));
    assert_eq!(peer.read_u8().await.unwrap(), 0x10);
    let connect_length = usize::from(peer.read_u8().await.unwrap());
    peer.read_exact(&mut vec![0; connect_length]).await.unwrap();
}

async fn connected(read_batch_size: usize) -> (AsyncClient, EventLoop, DuplexStream) {
    let (socket, mut peer) = tokio::io::duplex(1024);
    let (client, mut eventloop) = manual_ack_client(read_batch_size, [socket]);
    handshake(&mut eventloop, &mut peer, false).await;
    (client, eventloop, peer)
}

#[tokio::test(start_paused = true)]
async fn ack_from_front_remains_valid_when_poll_yields_same_event() {
    let (client, mut eventloop, mut peer) = connected(2).await;
    peer.write_all(&[QOS0, ORIGINAL].concat()).await.unwrap();
    assert!(
        matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::Publish(p)) if p.pkid == 0)
    );
    let Some(Event::Incoming(Packet::Publish(original))) = eventloop.state.events.front() else {
        panic!("expected buffered original delivery")
    };
    client.try_ack(original).unwrap();
    assert!(
        matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::Publish(p)) if p.pkid == 7)
    );
    let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
    assert!(
        matches!(result, Ok(Ok(Event::Outgoing(Outgoing::PubAck(7))))),
        "{result:?}"
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn removing_fresh_publish_directly_does_not_reuse_previous_ack() {
    let (client, mut eventloop, mut peer) = connected(2).await;
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
        panic!("expected original delivery")
    };
    let old_ack = client.prepare_delivery_ack(&original).unwrap();
    client.try_ack_delivery(&old_ack).unwrap();
    assert!(matches!(
        client.try_ack_delivery(&old_ack),
        Err(rumqttc::ClientError::RequestChannelFull(_))
    ));
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);

    peer.write_all(&[QOS0, FRESH].concat()).await.unwrap();
    assert!(
        matches!(eventloop.poll().await.unwrap(), Event::Incoming(Packet::Publish(p)) if p.pkid == 0)
    );
    client.try_ack_delivery(&old_ack).unwrap();
    let Some(Event::Incoming(Packet::Publish(fresh))) = eventloop.state.events.pop_front() else {
        panic!("expected the buffered fresh delivery");
    };
    assert_eq!(fresh.pkid, original.pkid);
    assert_eq!(fresh.payload.as_ref(), b"n");
    let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
    assert!(
        result.is_err(),
        "fresh delivery was acknowledged by its predecessor's ACK: {result:?}"
    );

    client.try_ack(&fresh).unwrap();
    assert_eq!(
        timeout(Duration::from_millis(50), eventloop.poll())
            .await
            .unwrap()
            .unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn replacing_public_state_keeps_delivery_tracking() {
    for use_snapshot in [true, false] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        let replacement = if use_snapshot {
            eventloop.state.clone()
        } else {
            rumqttc::MqttState::builder(16)
                .ack_mode(AckMode::Manual)
                .build()
        };
        let mut old_state = std::mem::replace(&mut eventloop.state, replacement);
        peer.write_all(ORIGINAL).await.unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected the received publish");
        };
        old_state.clean();
        client.try_ack(&delivery).unwrap();
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn cleaning_removed_state_before_poll_preserves_replacement_ack() {
    let (client, mut eventloop, mut peer) = connected(1).await;
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
        panic!("expected the received publish");
    };

    let replacement = eventloop.state.clone();
    let mut old_state = std::mem::replace(&mut eventloop.state, replacement);
    old_state.clean();
    client.try_ack(&delivery).unwrap();

    assert_eq!(
        timeout(Duration::from_millis(50), eventloop.poll())
            .await
            .unwrap()
            .unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn installing_cleaned_state_drops_ack_for_discarded_delivery() {
    let (client, mut eventloop, mut peer) = connected(1).await;
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
        panic!("expected the original delivery");
    };
    let old_ack = client.prepare_delivery_ack(&original).unwrap();

    let mut replacement = eventloop.state.clone();
    replacement.clean();
    eventloop.state = replacement;
    client.try_ack_delivery(&old_ack).unwrap();
    let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
    assert!(
        result.is_err(),
        "discarded delivery's ACK was processed: {result:?}"
    );

    peer.write_all(FRESH).await.unwrap();
    let Event::Incoming(Packet::Publish(fresh)) = eventloop.poll().await.unwrap() else {
        panic!("expected the fresh delivery");
    };
    client.try_ack(&fresh).unwrap();
    assert_eq!(
        timeout(Duration::from_millis(50), eventloop.poll())
            .await
            .unwrap()
            .unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn reconnect_preserves_qos2_delivery_only_for_a_resumed_session() {
    for (session_present, replace_state) in [(true, false), (true, true), (false, false)] {
        let (first, mut first_peer) = tokio::io::duplex(1024);
        let (second, mut second_peer) = tokio::io::duplex(1024);
        let (client, mut eventloop) = manual_ack_client(1, [first, second]);
        handshake(&mut eventloop, &mut first_peer, false).await;

        let mut publish = [0x34, 7, 0, 1, b'a', 0, 7, 0, b'o'];
        first_peer.write_all(&publish).await.unwrap();
        let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
            panic!("expected initial QoS 2 delivery");
        };
        let old_ack = client.prepare_delivery_ack(&original).unwrap();
        client.try_ack_delivery(&old_ack).unwrap();
        // Force cleanup before the queued ACK can win arbitration on the old connection.
        drop(first_peer);
        if replace_state {
            eventloop.state = eventloop.state.clone();
        }
        eventloop.clean();

        handshake(&mut eventloop, &mut second_peer, session_present).await;
        if session_present {
            publish[0] |= 0x08; // DUP
        } else {
            *publish.last_mut().unwrap() = b'n';
        }
        second_peer.write_all(&publish).await.unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected QoS 2 delivery after reconnect");
        };
        assert_eq!(delivery.pkid, original.pkid);
        assert_eq!(delivery.dup, session_present);
        assert!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .is_err()
        );

        if replace_state {
            client.try_ack_delivery(&old_ack).unwrap();
        } else if session_present {
            client.try_ack(&original).unwrap();
        } else {
            client.try_ack_delivery(&old_ack).unwrap();
            assert!(
                timeout(Duration::from_millis(50), eventloop.poll())
                    .await
                    .is_err()
            );
            client.try_ack(&delivery).unwrap();
        }
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .expect("the delivery's manual ACK should reach the broker")
                .unwrap(),
            Event::Outgoing(Outgoing::PubRec(7))
        );
        assert_eq!(second_peer.read_u32().await.unwrap(), 0x5002_0007);
    }
}

fn install_independent_state_with_publish(
    eventloop: &mut EventLoop,
    mut publish: rumqttc::Publish,
) -> rumqttc::Publish {
    let mut replacement = rumqttc::MqttState::builder(16)
        .ack_mode(AckMode::Manual)
        .build();
    publish.payload = bytes::Bytes::from_static(b"n");
    replacement
        .handle_incoming_packet(Packet::Publish(publish))
        .unwrap();
    let Some(Event::Incoming(Packet::Publish(delivery))) = replacement.events.pop_front() else {
        panic!("expected the replacement's delivery");
    };
    eventloop.state = replacement;
    delivery
}

fn redirect_client(sockets: impl IntoIterator<Item = DuplexStream>) -> (AsyncClient, EventLoop) {
    let sockets = Mutex::new(sockets.into_iter().collect::<VecDeque<_>>());
    let mut options = manual_ack_options(1);
    options
        .set_session_store_scope("shared")
        .set_redirect_policy(rumqttc::RedirectPolicy::new(
            std::num::NonZeroUsize::new(2).unwrap(),
            |context| {
                let reference = &context.references[0];
                let mut profile = rumqttc::RedirectTargetProfile::isolated(
                    reference.clone(),
                    rumqttc::Transport::tcp(),
                )
                .unwrap();
                if reference.raw() == "c" {
                    profile = profile.client_id(rumqttc::RedirectClientId::Reuse).session(
                        rumqttc::RedirectSession::Reuse {
                            store_scope: "shared".into(),
                        },
                    );
                }
                rumqttc::RedirectDecision::follow(profile)
            },
        ))
        .set_socket_connector(move |host, _| {
            let socket = if host == "b:1883" {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "isolated target unavailable",
                ))
            } else {
                assert!(host == "localhost:1883" || host == "c:1883");
                Ok(sockets.lock().unwrap().pop_front().unwrap())
            };
            async move { socket }
        });
    AsyncClient::builder(options).capacity(1).build()
}

async fn expect_isolated_target_failure(eventloop: &mut EventLoop) {
    assert!(matches!(
        eventloop.poll().await,
        Err(rumqttc::ConnectionError::Redirect(rumqttc::RedirectError {
            failure: rumqttc::RedirectFailure::FollowFailed(_),
            ..
        }))
    ));
    assert_eq!(eventloop.state.outbound_diagnostics().incoming_pub, 0);
}

#[tokio::test(start_paused = true)]
async fn fresh_temporary_target_cannot_acknowledge_a_delivery_at_the_origin() {
    for chained in [false, true] {
        let (first, mut origin) = tokio::io::duplex(1024);
        let (second, mut target) = tokio::io::duplex(1024);
        let (third, mut returned) = tokio::io::duplex(1024);
        let (client, mut eventloop) = redirect_client([first, second, third]);
        // Allow a broker-only resume to exercise packet ID reuse even when
        // strict reconciliation would reject the origin's Session Present.
        eventloop
            .options
            .set_broker_session_resume_policy(rumqttc::BrokerSessionResumePolicy::AllowBrokerOnly);
        handshake(&mut eventloop, &mut origin, false).await;
        origin
            .write_all(&[0xe0, 6, 0x9c, 4, 0x1c, 0, 1, b'c'])
            .await
            .unwrap();
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Redirect(_)
        ));
        handshake(&mut eventloop, &mut target, false).await;
        target
            .write_all(&[0x34, 7, 0, 1, b'a', 0, 7, 0, b't'])
            .await
            .unwrap();
        let Event::Incoming(Packet::Publish(received)) = eventloop.poll().await.unwrap() else {
            panic!("expected target delivery");
        };
        let target_ack = client.prepare_delivery_ack(&received).unwrap();

        if chained {
            target
                .write_all(&[0xe0, 6, 0x9c, 4, 0x1c, 0, 1, b'b'])
                .await
                .unwrap();
            assert!(matches!(
                eventloop.poll().await.unwrap(),
                Event::Redirect(_)
            ));
            expect_isolated_target_failure(&mut eventloop).await;
        } else {
            drop(target);
            assert!(eventloop.poll().await.is_err());
        }
        handshake(&mut eventloop, &mut returned, true).await;
        returned
            .write_all(&[0x3c, 7, 0, 1, b'a', 0, 7, 0, b'o'])
            .await
            .unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected origin delivery");
        };
        client.try_ack_delivery(&target_ack).unwrap();
        assert!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_millis(50), returned.read_u8())
                .await
                .is_err()
        );
        client.try_ack(&delivery).unwrap();
        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubRec(7))
        );
        assert_eq!(returned.read_u32().await.unwrap(), 0x5002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn rollback_skips_pubrec_completed_while_the_origin_is_parked() {
    for after_rollback in [false, true] {
        let (first, mut origin) = tokio::io::duplex(1024);
        let (second, mut resumed) = tokio::io::duplex(1024);
        let (client, mut eventloop) = redirect_client([first, second]);
        handshake(&mut eventloop, &mut origin, false).await;
        let mut publish = [0x34, 7, 0, 1, b'a', 0, 7, 0, b'o'];
        origin.write_all(&publish).await.unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected the origin delivery");
        };
        let mut snapshot = eventloop.state.clone();
        let ack = client.prepare_delivery_ack(&delivery).unwrap();

        origin
            .write_all(&[0xe0, 6, 0x9c, 4, 0x1c, 0, 1, b'b'])
            .await
            .unwrap();
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Redirect(_)
        ));
        if after_rollback {
            expect_isolated_target_failure(&mut eventloop).await;
        }
        let request = rumqttc::Request::PubRec(rumqttc::PubRec::new(7, None));
        assert!(matches!(
            snapshot.handle_outgoing_packet(request).unwrap(),
            Some(Packet::PubRec(_))
        ));
        if !after_rollback {
            expect_isolated_target_failure(&mut eventloop).await;
        }
        handshake(&mut eventloop, &mut resumed, true).await;

        client.try_ack_delivery(&ack).unwrap();
        assert!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_millis(50), resumed.read_u8())
                .await
                .is_err()
        );

        // Only the snapshot that produced PUBREC advanced to the PUBREL stage.
        let pubrel = Packet::PubRel(rumqttc::PubRel::new(7, None));
        assert_eq!(
            snapshot.handle_incoming_packet(pubrel).unwrap(),
            Some(Packet::PubComp(rumqttc::PubComp::new(7, None)))
        );

        // The event loop can still process a redelivery with its own handle.
        publish[0] |= 0x08;
        resumed.write_all(&publish).await.unwrap();
        let Event::Incoming(Packet::Publish(retry)) = eventloop.poll().await.unwrap() else {
            panic!("expected redelivery");
        };
        assert_ne!(retry.delivery_id, delivery.delivery_id);
        client.try_ack(&retry).unwrap();
        assert_eq!(
            eventloop.poll().await.unwrap(),
            Event::Outgoing(Outgoing::PubRec(7))
        );
        assert_eq!(resumed.read_u32().await.unwrap(), 0x5002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn isolated_redirect_rollback_restores_qos2_ack_only_if_origin_session_resumes() {
    // Reconnect directly, through a shared target, or through a shared
    // target that redirects again to an unavailable isolated broker.
    for redirects in [b"".as_slice(), b"c", b"cb"] {
        for session_present in [true, false] {
            let (first, mut origin) = tokio::io::duplex(1024);
            let (second, mut resumed_origin) = tokio::io::duplex(1024);
            let (sockets, targets): (Vec<_>, Vec<_>) =
                redirects.iter().map(|_| tokio::io::duplex(1024)).unzip();
            let (client, mut eventloop) =
                redirect_client([first, second].into_iter().chain(sockets));
            handshake(&mut eventloop, &mut origin, false).await;
            let mut publish = [0x34, 7, 0, 1, b'a', 0, 7, 0, b'o'];
            origin.write_all(&publish).await.unwrap();
            let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
                panic!("expected the origin delivery");
            };
            let ack = client.prepare_delivery_ack(&original).unwrap();

            // DISCONNECT (Use Another Server), with Server Reference "b".
            origin
                .write_all(&[0xe0, 6, 0x9c, 4, 0x1c, 0, 1, b'b'])
                .await
                .unwrap();
            assert!(matches!(
                eventloop.poll().await.unwrap(),
                Event::Redirect(_)
            ));
            client.try_ack_delivery(&ack).unwrap();
            expect_isolated_target_failure(&mut eventloop).await;

            for (&reference, target) in redirects.iter().zip(targets) {
                resumed_origin
                    .write_all(&[0x20, 7, 0, 0x9c, 4, 0x1c, 0, 1, reference])
                    .await
                    .unwrap();
                assert!(matches!(
                    eventloop.poll().await.unwrap(),
                    Event::Redirect(_)
                ));
                if reference == b'b' {
                    expect_isolated_target_failure(&mut eventloop).await;
                }
                resumed_origin = target;
            }
            handshake(&mut eventloop, &mut resumed_origin, session_present).await;
            if session_present {
                publish[0] |= 0x08; // DUP
            } else {
                *publish.last_mut().unwrap() = b'n';
            }
            resumed_origin.write_all(&publish).await.unwrap();
            let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
                panic!("expected the delivery after reconnecting to the origin");
            };
            assert_eq!(delivery.pkid, original.pkid);
            assert!(
                timeout(Duration::from_millis(50), eventloop.poll())
                    .await
                    .is_err()
            );

            client.try_ack_delivery(&ack).unwrap();
            if !session_present {
                assert!(
                    timeout(Duration::from_millis(50), eventloop.poll())
                        .await
                        .is_err()
                );
                client.try_ack(&delivery).unwrap();
            }
            assert_eq!(
                timeout(Duration::from_millis(50), eventloop.poll())
                    .await
                    .unwrap()
                    .unwrap(),
                Event::Outgoing(Outgoing::PubRec(7))
            );
            assert_eq!(resumed_origin.read_u32().await.unwrap(), 0x5002_0007);

            // The client's ACK advanced the live handshake, so PUBCOMP must
            // indicate success even when the session resumed via another hop.
            resumed_origin.write_all(&[0x62, 2, 0, 7]).await.unwrap();
            assert!(matches!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::PubRel(rel)) if rel.pkid == 7
            ));
            assert_eq!(resumed_origin.read_u32().await.unwrap(), 0x7002_0007);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn ack_before_adopting_an_independent_state_binds_to_its_delivery() {
    for submit_old_ack in [false, true] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        peer.write_all(ORIGINAL).await.unwrap();
        let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
            panic!("expected the original delivery");
        };

        let fresh = install_independent_state_with_publish(&mut eventloop, original.clone());
        assert_eq!(original.pkid, fresh.pkid);

        if submit_old_ack {
            client.try_ack(&original).unwrap();
            let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
            assert!(
                result.is_err(),
                "the old ACK reached the replacement: {result:?}"
            );
        }
        client.try_ack(&fresh).unwrap();
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn cloned_direct_delivery_cannot_send_a_second_ack() {
    let (client, mut eventloop, mut peer) = connected(1).await;
    let mut publish = rumqttc::Publish::new("a", rumqttc::QoS::AtLeastOnce, "direct", None);
    publish.pkid = 7;
    eventloop
        .state
        .handle_incoming_packet(Packet::Publish(publish))
        .unwrap();
    let Some(Event::Incoming(Packet::Publish(delivery))) = eventloop.state.events.pop_front()
    else {
        panic!("expected the direct delivery");
    };
    let snapshot = eventloop.state.clone();
    let ack = client.prepare_delivery_ack(&delivery).unwrap();
    client.try_ack_delivery(&ack).unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);

    eventloop.state = snapshot;
    client.try_ack_delivery(&ack).unwrap();
    let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
    assert!(
        result.is_err(),
        "a cloned state reactivated the ACK: {result:?}"
    );
    assert!(
        timeout(Duration::from_millis(50), peer.read_u8())
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn automatic_reply_on_a_clone_keeps_the_live_manual_ack_valid() {
    for (header, outgoing, wire) in [
        (0x32, Outgoing::PubAck(7), 0x4002_0007),
        (0x34, Outgoing::PubRec(7), 0x5002_0007),
    ] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        let mut bytes = ORIGINAL.to_vec();
        bytes[0] = header;
        peer.write_all(&bytes).await.unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected a manual delivery");
        };
        let mut detached = eventloop.state.clone();
        detached.ack_mode = AckMode::Automatic;
        let mut retry = delivery.clone();
        retry.dup = true;
        let response = detached
            .handle_incoming_packet(Packet::Publish(retry))
            .unwrap();
        assert!(matches!(
            response,
            Some(Packet::PubAck(_) | Packet::PubRec(_))
        ));

        client.try_ack(&delivery).unwrap();
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(outgoing)
        );
        assert_eq!(peer.read_u32().await.unwrap(), wire);
    }
}

#[tokio::test(start_paused = true)]
async fn direct_retry_before_snapshot_adoption_reuses_only_outstanding_deliveries() {
    use rumqttc::{PubAck, PubRec, Request};

    for completed in [false, true] {
        for (header, request, outgoing, wire) in [
            (
                0x32,
                Request::PubAck(PubAck::new(7, None)),
                Outgoing::PubAck(7),
                0x4002_0007,
            ),
            (
                0x34,
                Request::PubRec(PubRec::new(7, None)),
                Outgoing::PubRec(7),
                0x5002_0007,
            ),
        ] {
            let (client, mut eventloop, mut peer) = connected(1).await;
            let mut bytes = ORIGINAL.to_vec();
            bytes[0] = header;
            peer.write_all(&bytes).await.unwrap();
            let Event::Incoming(Packet::Publish(mut publish)) = eventloop.poll().await.unwrap()
            else {
                panic!("expected a manual delivery");
            };
            let original = publish.delivery_id.unwrap();
            let snapshot = eventloop.state.clone();
            let mut removed = std::mem::replace(&mut eventloop.state, snapshot);
            if completed {
                assert!(removed.handle_outgoing_packet(request).unwrap().is_some());
            }

            publish.dup = true;
            eventloop
                .state
                .handle_incoming_packet(Packet::Publish(publish))
                .unwrap();
            let Some(Event::Incoming(Packet::Publish(retry))) = eventloop.state.events.pop_front()
            else {
                panic!("expected a direct redelivery");
            };
            if completed {
                assert_ne!(retry.delivery_id.unwrap(), original);
            } else {
                assert_eq!(retry.delivery_id.unwrap(), original);
            }
            client.try_ack(&retry).unwrap();
            assert_eq!(
                timeout(Duration::from_millis(50), eventloop.poll())
                    .await
                    .unwrap()
                    .unwrap(),
                Event::Outgoing(outgoing)
            );
            assert_eq!(peer.read_u32().await.unwrap(), wire);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn snapshot_cannot_revive_an_ack_completed_through_the_state_api() {
    use rumqttc::{PubAck, PubRec, QoS, Request};

    for adopted in [false, true] {
        for (qos, request) in [
            (QoS::AtLeastOnce, Request::PubAck(PubAck::new(7, None))),
            (QoS::ExactlyOnce, Request::PubRec(PubRec::new(7, None))),
        ] {
            let (client, mut eventloop, mut peer) = connected(1).await;
            let delivery = if adopted {
                let mut bytes = ORIGINAL.to_vec();
                if qos == QoS::ExactlyOnce {
                    bytes[0] = 0x34;
                }
                peer.write_all(&bytes).await.unwrap();
                let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap()
                else {
                    panic!("expected the received publish");
                };
                delivery
            } else {
                let mut publish = rumqttc::Publish::new("a", qos, "direct", None);
                publish.pkid = 7;
                install_independent_state_with_publish(&mut eventloop, publish)
            };
            let ack = client.prepare_delivery_ack(&delivery).unwrap();
            let snapshot = eventloop.state.clone();

            let packet = eventloop.state.handle_outgoing_packet(request).unwrap();
            assert!(matches!(
                packet,
                Some(Packet::PubAck(_) | Packet::PubRec(_))
            ));

            eventloop.state = snapshot;
            client.try_ack_delivery(&ack).unwrap();
            let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
            assert!(
                result.is_err(),
                "snapshot reactivated {qos:?} ACK (adopted={adopted}): {result:?}"
            );
            assert!(
                timeout(Duration::from_millis(50), peer.read_u8())
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn unbound_raw_ack_cannot_acknowledge_an_older_snapshot() {
    let (client, mut eventloop, mut peer) = connected(1).await;
    let mut replacement = eventloop.state.clone();
    for (state, payload) in [(&mut replacement, "older"), (&mut eventloop.state, "newer")] {
        let mut publish = rumqttc::Publish::new("a", rumqttc::QoS::AtLeastOnce, payload, None);
        publish.pkid = 7;
        state
            .handle_incoming_packet(Packet::Publish(publish))
            .unwrap();
    }
    let Some(Event::Incoming(Packet::Publish(newer))) = eventloop.state.events.pop_front() else {
        panic!("expected direct delivery");
    };
    client
        .try_manual_ack(client.prepare_ack(&newer).unwrap())
        .unwrap();
    eventloop.state = replacement;

    let Event::Incoming(Packet::Publish(older)) = eventloop.poll().await.unwrap() else {
        panic!("expected the replacement delivery");
    };
    assert_ne!(older.delivery_id, newer.delivery_id);
    assert!(
        timeout(Duration::from_millis(50), eventloop.poll())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(50), peer.read_u8())
            .await
            .is_err()
    );

    client
        .try_manual_ack(client.prepare_ack(&older).unwrap())
        .unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn raw_ack_requires_polling_the_replacement_state_before_submission() {
    for old_delivery_pending in [true, false] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        peer.write_all(ORIGINAL).await.unwrap();
        let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
            panic!("expected the original delivery");
        };
        client
            .try_manual_ack(client.prepare_ack(&original).unwrap())
            .unwrap();
        if !old_delivery_pending {
            assert_eq!(
                eventloop.poll().await.unwrap(),
                Event::Outgoing(Outgoing::PubAck(7))
            );
            assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
        }

        let fresh = install_independent_state_with_publish(&mut eventloop, original);
        if !old_delivery_pending {
            client
                .try_manual_ack(client.prepare_ack(&fresh).unwrap())
                .unwrap();
        }
        let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
        assert!(
            result.is_err(),
            "raw ACK submitted before adoption reached the replacement: {result:?}"
        );
        assert!(
            timeout(Duration::from_millis(50), peer.read_u8())
                .await
                .is_err()
        );

        client
            .try_manual_ack(client.prepare_ack(&fresh).unwrap())
            .unwrap();
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn completing_a_queued_ack_in_automatic_mode_retires_the_delivery() {
    let qos2 = [0x34, 7, 0, 1, b'a', 0, 7, 0, b'o'];
    for (publish, outgoing, wire) in [
        (ORIGINAL, Outgoing::PubAck(7), 0x4002_0007),
        (qos2.as_slice(), Outgoing::PubRec(7), 0x5002_0007),
    ] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        peer.write_all(publish).await.unwrap();
        let Event::Incoming(Packet::Publish(delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected the manual delivery");
        };
        let ack = client.prepare_delivery_ack(&delivery).unwrap();
        client.try_ack_delivery(&ack).unwrap();
        eventloop.state.ack_mode = AckMode::Automatic;
        assert_eq!(eventloop.poll().await.unwrap(), Event::Outgoing(outgoing));
        assert_eq!(peer.read_u32().await.unwrap(), wire);

        client.try_ack_delivery(&ack).unwrap();
        let result = timeout(Duration::from_millis(50), eventloop.poll()).await;
        assert!(
            result.is_err(),
            "the retired handle interrupted polling: {result:?}"
        );
        peer.write_all(QOS0).await.unwrap();
        assert!(matches!(
            eventloop.poll().await.unwrap(),
            Event::Incoming(Packet::Publish(publish)) if publish.pkid == 0
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn copying_a_received_topic_preserves_a_valid_ack() {
    for prepared in [false, true] {
        let (client, mut eventloop, mut peer) = connected(1).await;
        peer.write_all(ORIGINAL).await.unwrap();
        let Event::Incoming(Packet::Publish(mut delivery)) = eventloop.poll().await.unwrap() else {
            panic!("expected the received publish");
        };
        let ack = client.prepare_delivery_ack(&delivery).unwrap();
        let copied = bytes::Bytes::copy_from_slice(&delivery.topic);
        assert_eq!(copied, delivery.topic);
        assert_ne!(copied.as_ptr(), delivery.topic.as_ptr());
        delivery.topic = copied;
        if prepared {
            drop(delivery);
            client.try_ack_delivery(&ack).unwrap();
        } else {
            client.try_ack(&delivery).unwrap();
        }
        assert_eq!(
            timeout(Duration::from_millis(50), eventloop.poll())
                .await
                .unwrap()
                .unwrap(),
            Event::Outgoing(Outgoing::PubAck(7))
        );
        assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
    }
}

#[tokio::test(start_paused = true)]
async fn editing_a_clone_preserves_its_identity_across_identical_deliveries() {
    let (client, mut eventloop, mut peer) = connected(1).await;
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(original)) = eventloop.poll().await.unwrap() else {
        panic!("expected first delivery")
    };
    let mut edited = original.clone();
    edited.topic = bytes::Bytes::copy_from_slice(&original.topic);
    edited.payload = bytes::Bytes::new();
    let handle = client.prepare_delivery_ack(&edited).unwrap();
    client.try_ack_delivery(&handle).unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);

    // Even byte-identical packets are different deliveries after PUBACK.
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(fresh)) = eventloop.poll().await.unwrap() else {
        panic!("expected second delivery")
    };
    assert_eq!(original, fresh);
    assert_ne!(original.delivery_id, fresh.delivery_id);
    client.try_ack(&edited).unwrap();
    assert!(
        timeout(Duration::from_millis(50), eventloop.poll())
            .await
            .is_err()
    );
    client.try_ack(&fresh).unwrap();
    assert_eq!(
        eventloop.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}

#[tokio::test(start_paused = true)]
async fn a_foreign_delivery_cannot_acknowledge_the_same_packet_id() {
    let (_first_client, mut first, mut origin) = connected(1).await;
    let (client, mut second, mut peer) = connected(1).await;
    origin.write_all(ORIGINAL).await.unwrap();
    peer.write_all(ORIGINAL).await.unwrap();
    let Event::Incoming(Packet::Publish(foreign)) = first.poll().await.unwrap() else {
        panic!("expected first client's delivery")
    };
    let Event::Incoming(Packet::Publish(local)) = second.poll().await.unwrap() else {
        panic!("expected second client's delivery")
    };
    client.try_ack(&foreign).unwrap();
    assert!(
        timeout(Duration::from_millis(50), second.poll())
            .await
            .is_err()
    );
    client.try_ack(&local).unwrap();
    assert_eq!(
        second.poll().await.unwrap(),
        Event::Outgoing(Outgoing::PubAck(7))
    );
    assert_eq!(peer.read_u32().await.unwrap(), 0x4002_0007);
}
