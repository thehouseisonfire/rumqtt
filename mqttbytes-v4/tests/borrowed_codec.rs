use mqttbytes_v4::QoS;
use mqttbytes_v4::borrowed::{
    ConnAckRef, ConnectAuthRef, ConnectRef, ConnectReturnCodeRef, LastWillRef, PacketIdRef,
    PacketRef, PublishRef, SubAckRef, SubscribeFilterRef, SubscribeFiltersRef,
    SubscribeReasonCodeRef, SubscribeReasonsRef, SubscribeRef, TopicFiltersRef, UnsubscribeRef,
    decode,
};

#[test]
fn v4_connect_distinguishes_identifier_rejection_from_malformed_packets() {
    use mqttbytes_v4::Error;

    // MQTT-3.1.3-8 requires CONNACK 0x02 for this otherwise complete CONNECT.
    let wire = *b"\x10\x0c\x00\x04MQTT\x04\x00\x00\x0a\x00\x00";
    assert!(matches!(
        decode(&wire, usize::MAX),
        Err(Error::ClientIdentifierRejected)
    ));
    #[cfg(feature = "alloc")]
    {
        let mut input = bytes::BytesMut::from(wire.as_slice());
        assert!(matches!(
            mqttbytes_v4::v4::Packet::read(&mut input, usize::MAX),
            Err(Error::ClientIdentifierRejected)
        ));
    }

    let mut invalid_flags = wire;
    invalid_flags[9] = 1;
    assert!(matches!(
        decode(&invalid_flags, usize::MAX),
        Err(Error::IncorrectPacketFormat)
    ));
    let mut trailing = wire.to_vec();
    trailing[1] += 1;
    trailing.push(0);
    assert!(matches!(
        decode(&trailing, usize::MAX),
        Err(Error::IncorrectPacketFormat)
    ));
    let mut clean = wire;
    clean[9] = 2;
    assert!(matches!(
        decode(&clean, usize::MAX),
        Ok((PacketRef::Connect(_), []))
    ));
}

fn roundtrip(packet: PacketRef<'_>) {
    let expected = packet.packet_type();
    let len = packet.encoded_len().unwrap();
    let mut output = [0xA5; 512];
    let mut exact = vec![0xA5; len];
    assert_eq!(packet.encode(&mut exact).unwrap(), len);
    if len != 0 {
        let mut short = vec![0xA5; len - 1];
        let original = short.clone();
        assert!(packet.encode(&mut short).is_err());
        assert_eq!(short, original);
    }
    let mut empty = [];
    assert!(packet.encode(&mut empty).is_err());
    assert_eq!(packet.encode(&mut output).unwrap(), len);
    assert_eq!(&output[..len], exact);
    assert!(output[len..].iter().all(|byte| *byte == 0xA5));
    let (decoded, remainder) = decode(&output[..len], usize::MAX).unwrap();
    assert_eq!(decoded.packet_type(), expected);
    assert_eq!(remainder, []);
    assert_eq!(decoded.encoded_len().unwrap(), len);

    #[cfg(feature = "alloc")]
    {
        let owned = packet.to_owned().unwrap();
        assert_eq!(decoded.to_owned().unwrap(), owned);
        let mut owned_wire = bytes::BytesMut::new();
        assert_eq!(owned.write(&mut owned_wire, len).unwrap(), len);
        assert_eq!(owned_wire.as_ref(), exact);

        let mut owned_input = bytes::BytesMut::from(exact.as_slice());
        assert_eq!(
            mqttbytes_v4::v4::Packet::read(&mut owned_input, usize::MAX).unwrap(),
            owned
        );
        assert!(owned_input.is_empty());
    }
}

#[test]
fn suback_roundtrips_a_batched_reason_list() {
    let reasons = [
        SubscribeReasonCodeRef::Success(QoS::AtMostOnce),
        SubscribeReasonCodeRef::Success(QoS::AtLeastOnce),
        SubscribeReasonCodeRef::Success(QoS::ExactlyOnce),
        SubscribeReasonCodeRef::Failure,
    ]
    .repeat(64);
    roundtrip(PacketRef::SubAck(SubAckRef {
        pkid: 7,
        return_codes: SubscribeReasonsRef::from_slice(&reasons),
    }));
}

#[test]
fn suback_rejects_an_invalid_reason_at_the_end_of_a_batch() {
    use mqttbytes_v4::Error;

    let mut wire = [0x90, 0x82, 0x04, 0, 1].to_vec();
    wire.extend([0, 1, 2, 0x80].repeat(128));
    *wire.last_mut().unwrap() = 0xff;
    assert!(matches!(
        decode(&wire, usize::MAX),
        Err(Error::InvalidSubscribeReasonCode(0xff))
    ));

    #[cfg(feature = "alloc")]
    {
        use bytes::{Bytes, BytesMut};
        use mqttbytes_v4::v4::{Packet, SubAck};

        let header = mqttbytes_v4::check(wire.iter(), usize::MAX).unwrap();
        assert!(matches!(
            SubAck::read(header, Bytes::copy_from_slice(&wire)),
            Err(Error::InvalidSubscribeReasonCode(0xff))
        ));

        let mut input = BytesMut::from(wire.as_slice());
        input.extend_from_slice(&[0xc0, 0]);
        assert!(matches!(
            Packet::read(&mut input, usize::MAX),
            Err(Error::InvalidSubscribeReasonCode(0xff))
        ));
        assert_eq!(&input[..], &[0xc0, 0]);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn malformed_v4_inputs_have_equivalent_borrowed_and_owned_errors() {
    let cases: &[&[u8]] = &[
        &[0x60, 0x02, 0x00, 0x01],       // MQTT-2.1.3-1: invalid PUBREL flags
        &[0x32, 0x03, 0x00, 0x01, b'a'], // missing packet identifier
        &[0x82, 0x02, 0x00, 0x00],       // MQTT-2.3.1-1: zero packet identifier
        &[0x30, 0x03, 0x00, 0x01, 0],    // MQTT-1.5.3-2: U+0000
        &[0xc0, 0x80, 0x00],             // MQTT-1.5.5-1: non-minimal remaining length
    ];
    for &wire in cases {
        let borrowed = decode(wire, usize::MAX).unwrap_err();
        let mut input = bytes::BytesMut::from(wire);
        let owned = mqttbytes_v4::v4::Packet::read(&mut input, usize::MAX).unwrap_err();
        assert_eq!(
            core::mem::discriminant(&borrowed),
            core::mem::discriminant(&owned)
        );
    }
}

#[test]
fn v4_publish_crosses_every_remaining_length_width_transactionally() {
    for (remaining, width) in [
        (127usize, 1usize),
        (128, 2),
        (16_383, 2),
        (16_384, 3),
        (2_097_151, 3),
        (2_097_152, 4),
    ] {
        let payload = vec![0x5a; remaining - 3];
        let packet = PacketRef::Publish(PublishRef {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: "a",
            pkid: None,
            payload: &payload,
        });
        let required = packet.encoded_len().unwrap();
        assert_eq!(required - remaining, 1 + width);
        let mut wire = vec![0xa5; required];
        assert_eq!(packet.encode(&mut wire).unwrap(), required);
        let (decoded, remainder) = decode(&wire, usize::MAX).unwrap();
        assert_eq!(remainder, []);
        assert_eq!(decoded.encoded_len().unwrap(), required);
        let mut short = vec![0xa5; required - 1];
        let original = short.clone();
        assert!(packet.encode(&mut short).is_err());
        assert_eq!(short, original);
    }
}

#[test]
fn every_v4_packet_class_roundtrips_without_allocator_api() {
    let will = LastWillRef {
        topic: "will/topic",
        message: b"bye",
        qos: QoS::AtLeastOnce,
        retain: true,
    };
    roundtrip(PacketRef::Connect(ConnectRef {
        keep_alive: 30,
        client_id: "client",
        clean_session: true,
        last_will: Some(will),
        auth: ConnectAuthRef::UsernamePassword {
            username: "user",
            password: b"secret",
        },
    }));
    roundtrip(PacketRef::ConnAck(ConnAckRef {
        session_present: true,
        code: ConnectReturnCodeRef::Success,
    }));
    roundtrip(PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: "a/b",
        pkid: Some(7),
        payload: b"payload",
    }));
    for packet in [
        PacketRef::PubAck(PacketIdRef { pkid: 1 }),
        PacketRef::PubRec(PacketIdRef { pkid: 1 }),
        PacketRef::PubRel(PacketIdRef { pkid: 1 }),
        PacketRef::PubComp(PacketIdRef { pkid: 1 }),
        PacketRef::UnsubAck(PacketIdRef { pkid: 1 }),
    ] {
        roundtrip(packet);
    }
    let filters = [SubscribeFilterRef {
        path: "a/+",
        qos: QoS::AtLeastOnce,
    }];
    roundtrip(PacketRef::Subscribe(SubscribeRef {
        pkid: 2,
        filters: SubscribeFiltersRef::from_slice(&filters),
    }));
    let reasons = [
        SubscribeReasonCodeRef::Success(QoS::AtLeastOnce),
        SubscribeReasonCodeRef::Failure,
    ];
    roundtrip(PacketRef::SubAck(SubAckRef {
        pkid: 2,
        return_codes: SubscribeReasonsRef::from_slice(&reasons),
    }));
    let topics = ["a/+", "b/#"];
    roundtrip(PacketRef::Unsubscribe(UnsubscribeRef {
        pkid: 3,
        topics: TopicFiltersRef::from_slice(&topics),
    }));
    roundtrip(PacketRef::PingReq);
    roundtrip(PacketRef::PingResp);
    roundtrip(PacketRef::Disconnect);
}

#[test]
fn v4_preflight_errors_leave_destination_unchanged() {
    let packet = PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"payload",
    });
    let mut output = [0xA5; 4];
    let original = output;
    assert!(packet.encode(&mut output).is_err());
    assert_eq!(output, original);

    // MQTT-3.3.1-2: DUP must be zero for QoS 0 PUBLISH packets.
    let packet = PacketRef::Publish(PublishRef {
        dup: true,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"",
    });
    let mut output = [0xA5; 64];
    let original = output;
    assert!(matches!(
        packet.encoded_len(),
        Err(mqttbytes_v4::Error::IncorrectPacketFormat)
    ));
    assert!(matches!(
        packet.encode(&mut output),
        Err(mqttbytes_v4::Error::IncorrectPacketFormat)
    ));
    assert_eq!(output, original);

    let invalid_filters = [SubscribeFilterRef {
        path: "invalid/#/filter",
        qos: QoS::AtMostOnce,
    }];
    let packet = PacketRef::Subscribe(SubscribeRef {
        pkid: 1,
        filters: SubscribeFiltersRef::from_slice(&invalid_filters),
    });
    let mut output = [0xA5; 64];
    let original = output;
    assert!(packet.encode(&mut output).is_err());
    assert_eq!(output, original);
}

#[cfg(feature = "alloc")]
#[test]
fn v4_owned_conversion_validates_public_packet_views() {
    let packet = PacketRef::Publish(PublishRef {
        dup: true,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"",
    });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v4::Error::IncorrectPacketFormat)
    ));

    let packet = PacketRef::PubAck(PacketIdRef { pkid: 0 });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v4::Error::PacketIdZero)
    ));
}

#[test]
fn frame_inspection_distinguishes_bad_flags_and_incomplete_payload() {
    use mqttbytes_v4::{Error, inspect};
    assert!(matches!(
        inspect(&[0x36, 90], 100),
        Err(Error::InvalidQoS(3))
    ));
    assert!(matches!(
        inspect(&[0xc1, 90], 100),
        Err(Error::IncorrectPacketFormat)
    ));
    assert!(matches!(
        inspect(&[0x30, 90], 100),
        Err(Error::InsufficientBytes(90))
    ));
    assert!(matches!(
        inspect(&[0x30, 90], 64),
        Err(Error::PayloadSizeLimitExceeded(90))
    ));
}

#[cfg(feature = "alloc")]
#[test]
fn owned_decode_retains_the_original_topic_and_payload_ranges() {
    use bytes::BytesMut;
    use mqttbytes_v4::v4::Packet;
    let mut stream = BytesMut::from(&b"\x30\x07\x00\x01tdata\xc0\x00"[..]);
    let storage = stream.as_ptr();
    let Packet::Publish(publish) = Packet::read(&mut stream, 100).unwrap() else {
        panic!("expected PUBLISH");
    };
    assert_eq!(publish.topic.as_ptr(), storage.wrapping_add(4));
    assert_eq!(publish.payload.as_ptr(), storage.wrapping_add(5));
    assert_eq!(Packet::read(&mut stream, 100).unwrap(), Packet::PingReq);
    assert_eq!(&publish.payload[..], b"data");
}

#[cfg(feature = "alloc")]
#[test]
fn standalone_subscribe_checks_the_header_and_all_filters() {
    use bytes::Bytes;
    use mqttbytes_v4::{Error, check, v4::Subscribe};

    let wire = Bytes::from_static(b"\x82\x0e\0\x01\0\x01a\x01\0\x05b/+/c\x02");
    let header = check(wire.iter(), usize::MAX).unwrap();
    let packet = Subscribe::read(header, wire).unwrap();
    assert_eq!(packet.pkid, 1);
    assert_eq!(packet.filters[0].path, "a");
    assert_eq!(packet.filters[0].qos, QoS::AtLeastOnce);
    assert_eq!(packet.filters[1].path, "b/+/c");
    assert_eq!(packet.filters[1].qos, QoS::ExactlyOnce);

    for malformed in [
        b"\x82\x0e\0\x01\0\x01a\x01\0\x05b/#/c\x02".as_slice(),
        b"\x82\x0e\0\x01\0\x01a\x01\0\x05b/+/c\x02\xc0\0",
        b"\x90\x03\0\x01\0",
    ] {
        assert!(matches!(
            Subscribe::read(header, Bytes::copy_from_slice(malformed)),
            Err(Error::IncorrectPacketFormat)
        ));
    }
}

#[cfg(feature = "alloc")]
#[test]
fn owned_unsubscribe_preserves_single_filter_capacity() {
    let mut input = bytes::BytesMut::from(&b"\xa2\x05\x00\x01\x00\x01a"[..]);
    let mqttbytes_v4::v4::Packet::Unsubscribe(packet) =
        mqttbytes_v4::v4::Packet::read(&mut input, usize::MAX).unwrap()
    else {
        panic!("expected UNSUBSCRIBE");
    };
    assert_eq!(packet.topics, ["a"]);
    assert_eq!(packet.topics.capacity(), 1);
}

#[cfg(feature = "alloc")]
#[test]
fn owned_size_limit_precedes_filter_validation() {
    use bytes::BytesMut;
    use mqttbytes_v4::{
        Error,
        v4::{Packet, Subscribe},
    };

    let mut subscribe = Subscribe::new("a\0b".repeat(1024), QoS::AtMostOnce);
    subscribe.pkid = 1;
    let packet = Packet::Subscribe(subscribe);
    let mut output = BytesMut::from(&b"prefix"[..]);
    assert!(matches!(
        packet.write(&mut output, 1024),
        Err(Error::OutgoingPacketTooLarge { pkt_size, max: 1024 }) if pkt_size == packet.size()
    ));
    assert_eq!(&output[..], b"prefix");
    assert!(matches!(
        packet.write(&mut output, packet.size()),
        Err(Error::MalformedPacket)
    ));
    assert_eq!(&output[..], b"prefix");
}

#[cfg(feature = "alloc")]
#[test]
fn owned_unsubscribe_checks_every_filter_and_preserves_buffer_boundaries() {
    use bytes::BytesMut;
    use mqttbytes_v4::{
        Error,
        v4::{Packet, Unsubscribe},
    };

    let mut packet = Unsubscribe {
        pkid: 1,
        topics: vec!["a/+".into(), "sensor#".into()],
    };
    let mut output = BytesMut::from(&b"prefix"[..]);
    assert!(matches!(
        packet.write(&mut output),
        Err(Error::IncorrectPacketFormat)
    ));
    assert_eq!(&output[..], b"prefix");

    packet.topics[1] = "sensor/#".into();
    let packet = Packet::Unsubscribe(packet);
    assert!(matches!(
        packet.write(&mut output, packet.size() - 1),
        Err(Error::OutgoingPacketTooLarge { .. })
    ));
    assert_eq!(&output[..], b"prefix");
    output.clear();
    packet.write(&mut output, usize::MAX).unwrap();
    output.extend_from_slice(b"\xc0\0");
    assert_eq!(Packet::read(&mut output, usize::MAX).unwrap(), packet);
    assert_eq!(&output[..], b"\xc0\0");

    let mut invalid = BytesMut::from(&b"\xa2\x08\0\x01\0\x01a\0\x01\xff\xc0\0"[..]);
    assert!(matches!(
        Packet::read(&mut invalid, usize::MAX),
        Err(Error::TopicNotUtf8 { .. })
    ));
    assert_eq!(&invalid[..], b"\xc0\0");
}

#[test]
fn inspect_rejects_ping_and_disconnect_bodies_before_they_arrive() {
    use mqttbytes_v4::{Error, inspect};

    for first in [0xc0, 0xd0, 0xe0] {
        assert!(matches!(
            inspect(&[first], usize::MAX),
            Err(Error::InsufficientBytes(1))
        ));
        assert!(inspect(&[first, 0], 0).is_ok());
        for header in [&[first, 1][..], &[first, 0x80, 1][..], &[first, 1, 42][..]] {
            assert!(matches!(
                inspect(header, usize::MAX),
                Err(Error::PayloadSizeIncorrect)
            ));
            assert!(matches!(
                decode(header, usize::MAX),
                Err(Error::PayloadSizeIncorrect)
            ));
        }
    }
}

#[test]
fn inspect_rejects_invalid_lengths_for_two_byte_packets() {
    use mqttbytes_v4::{Error, inspect};

    for first in [0x20, 0x40, 0x50, 0x62, 0x70, 0xb0] {
        for header in [&[first, 0][..], &[first, 1], &[first, 3], &[first, 0x80, 1]] {
            assert!(matches!(
                inspect(header, usize::MAX),
                Err(Error::PayloadSizeIncorrect)
            ));
            assert!(matches!(
                decode(header, usize::MAX),
                Err(Error::PayloadSizeIncorrect)
            ));
        }
        assert!(matches!(
            inspect(&[first, 2], 2),
            Err(Error::InsufficientBytes(2))
        ));
        let last = u8::from(first != 0x20);
        let valid = [first, 2, 0, last];
        assert_eq!(inspect(&valid, 2).unwrap().frame_len, valid.len());
        assert!(matches!(decode(&valid, 2), Ok((_, []))));
    }
}

#[cfg(feature = "alloc")]
#[test]
fn owned_ping_reads_exactly_one_frame_and_rejects_a_body() {
    use bytes::BytesMut;
    use mqttbytes_v4::{Error, v4::Packet};

    let mut input = BytesMut::from(&b"\xc0\0\xd0\0"[..]);
    assert_eq!(Packet::read(&mut input, 0).unwrap(), Packet::PingReq);
    assert_eq!(&input[..], b"\xd0\0");
    assert_eq!(Packet::read(&mut input, 0).unwrap(), Packet::PingResp);
    assert_eq!(&input[..], b"");

    for first in [0xc0, 0xd0] {
        let malformed = [first, 1, 42, 0xc0, 0];
        let mut input = BytesMut::from(malformed.as_slice());
        assert!(matches!(
            Packet::read(&mut input, usize::MAX),
            Err(Error::PayloadSizeIncorrect)
        ));
        assert_eq!(&input[..], malformed);

        let flags = [first | 1, 0];
        let mut input = BytesMut::from(flags.as_slice());
        assert!(matches!(
            Packet::read(&mut input, usize::MAX),
            Err(Error::IncorrectPacketFormat)
        ));
        assert_eq!(&input[..], flags);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn owned_identifier_acks_consume_only_the_complete_frame() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v4::{
        Error, FixedHeader,
        v4::{Packet, PubAck, PubComp, PubRec, PubRel, UnsubAck},
    };

    for first in [0x40, 0x50, 0x62, 0x70, 0xb0] {
        let read = |header, frame| match first {
            0x40 => PubAck::read(header, frame).map(Packet::PubAck),
            0x50 => PubRec::read(header, frame).map(Packet::PubRec),
            0x62 => PubRel::read(header, frame).map(Packet::PubRel),
            0x70 => PubComp::read(header, frame).map(Packet::PubComp),
            _ => UnsubAck::read(header, frame).map(Packet::UnsubAck),
        };
        let header = FixedHeader::new(first, 1, 2);
        let wire = Bytes::from(vec![first, 2, 0x12, 0x34, 0xc0, 0]);
        let frame = wire.slice(..4);
        let expected = decode(&frame, 2).unwrap().0.to_owned().unwrap();
        assert_eq!(read(header, frame.clone()).unwrap(), expected);
        assert!(matches!(
            read(header, wire.clone()),
            Err(Error::IncorrectPacketFormat)
        ));
        assert!(matches!(
            read(FixedHeader::new(first, 2, 2), frame.clone()),
            Err(Error::IncorrectPacketFormat)
        ));
        assert!(matches!(
            read(header, Bytes::from(vec![first | 1, 2, 0, 1])),
            Err(Error::IncorrectPacketFormat)
        ));
        assert!(matches!(
            read(header, frame.slice(..3)),
            Err(Error::InsufficientBytes(1))
        ));
        assert!(matches!(
            read(header, Bytes::from(vec![first, 2, 0, 0])),
            Err(Error::PacketIdZero)
        ));

        let mut input = BytesMut::from(&wire[..]);
        assert!(matches!(
            Packet::read(&mut input, 1),
            Err(Error::PayloadSizeLimitExceeded(2))
        ));
        assert_eq!(input, wire);
        assert_eq!(Packet::read(&mut input, 2).unwrap(), expected);
        assert_eq!(&input[..], &[0xc0, 0]);

        let mut invalid = BytesMut::from(&[first, 2, 0, 0, 0xc0, 0][..]);
        assert!(matches!(
            Packet::read(&mut invalid, 2),
            Err(Error::PacketIdZero)
        ));
        assert_eq!(&invalid[..], &[0xc0, 0]);
        for malformed in [&[first, 2, 1][..], &[first | 1, 2, 0, 1], &[first, 1, 0]] {
            let mut input = BytesMut::from(malformed);
            assert!(Packet::read(&mut input, 2).is_err());
            assert_eq!(&input[..], malformed);
        }
    }
    assert!(matches!(
        PubAck::read(
            FixedHeader::new(0x50, 1, 2),
            Bytes::from_static(b"\x50\x02\0\x01")
        ),
        Err(Error::IncorrectPacketFormat)
    ));
}
