use mqttbytes_v5::QoS;
use mqttbytes_v5::borrowed::{
    AckRef, AuthRef, ConnAckRef, ConnectAuthRef, ConnectRef, DisconnectRef, LastWillRef, PacketRef,
    PropertiesRef, PropertyRef, PublishRef, ReasonAckRef, ReasonCodesRef, SubscribeFilterRef,
    SubscribeFiltersRef, SubscribeRef, TopicFiltersRef, UnsubscribeRef, decode,
};

fn roundtrip(packet: PacketRef<'_>) {
    let expected = packet.packet_type();
    let len = packet.encoded_len().unwrap();
    let mut output = [0xA5; 1024];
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
    let (decoded, remainder) = decode(&output[..len], None).unwrap();
    assert_eq!(decoded.packet_type(), expected);
    assert_eq!(remainder, []);
    assert_eq!(decoded.encoded_len().unwrap(), len);

    #[cfg(feature = "alloc")]
    {
        let owned = packet.to_owned().unwrap();
        assert_eq!(decoded.to_owned().unwrap(), owned);
        let mut owned_wire = bytes::BytesMut::new();
        assert_eq!(
            owned
                .write(&mut owned_wire, Some(u32::try_from(len).unwrap()))
                .unwrap(),
            len
        );
        assert_eq!(owned_wire.as_ref(), exact);

        let mut owned_input = bytes::BytesMut::from(exact.as_slice());
        assert_eq!(
            mqttbytes_v5::v5::Packet::read(&mut owned_input, None).unwrap(),
            owned
        );
        assert!(owned_input.is_empty());
    }
}

#[test]
fn acknowledgements_roundtrip_batched_reasons_with_properties() {
    let reason = "a".repeat(256);
    let properties = [
        PropertyRef::ReasonString(&reason),
        PropertyRef::UserProperty("key", "one"),
        PropertyRef::UserProperty("key", "two"),
    ];
    let properties = PropertiesRef::from_slice(&properties);
    roundtrip(PacketRef::SubAck(ReasonAckRef {
        pkid: 1,
        reasons: ReasonCodesRef::from_slice(&[0, 1, 2, 128].repeat(32)),
        properties,
    }));
    roundtrip(PacketRef::UnsubAck(ReasonAckRef {
        pkid: 2,
        reasons: ReasonCodesRef::from_slice(&[0, 17, 128, 135].repeat(32)),
        properties,
    }));
    roundtrip(PacketRef::PubAck(AckRef {
        pkid: 3,
        reason: 0,
        properties,
    }));
}

#[test]
fn reason_list_validation_uses_the_destination_packet_type() {
    use mqttbytes_v5::Error;

    let wire = b"\xb0\x05\0\x01\0\0\x11";
    let (PacketRef::UnsubAck(ack), _) = decode(wire, None).unwrap() else {
        panic!("expected UNSUBACK");
    };
    let mut output = [0xa5; 7];
    let packet = PacketRef::SubAck(ack);
    assert!(matches!(
        packet.encoded_len(),
        Err(Error::InvalidSubscribeReasonCode(17))
    ));
    assert!(matches!(
        packet.encode(&mut output),
        Err(Error::InvalidSubscribeReasonCode(17))
    ));
    assert_eq!(output, [0xa5; 7]);
}

#[cfg(feature = "alloc")]
#[test]
fn borrowed_and_owned_ack_readers_agree_on_every_reason_code() {
    use bytes::BytesMut;
    use mqttbytes_v5::{Error, v5::Packet};

    for first in [0x90, 0xb0] {
        for code in 0..=u8::MAX {
            let wire = [first, 5, 0, 1, 0, 0, code];
            let borrowed = decode(&wire, None);
            let mut input = BytesMut::from(wire.as_slice());
            match borrowed {
                Ok((packet, [])) => assert_eq!(
                    Packet::read(&mut input, None).unwrap(),
                    packet.to_owned().unwrap()
                ),
                Err(Error::InvalidSubscribeReasonCode(borrowed_code)) => assert!(matches!(
                    Packet::read(&mut input, None),
                    Err(Error::InvalidSubscribeReasonCode(owned_code))
                        if owned_code == borrowed_code && owned_code == code
                )),
                other => panic!("unexpected borrowed decode {other:?}"),
            }
            assert!(input.is_empty());
        }
    }
}

#[test]
fn subscribe_reports_retain_handling_after_reserved_bits_and_before_qos() {
    use mqttbytes_v5::Error;

    for (options, expected) in [
        (0x30, Error::InvalidRetainForwardRule(3)),
        (0x33, Error::InvalidRetainForwardRule(3)),
        (0x43, Error::IncorrectPacketFormat),
        (0x70, Error::IncorrectPacketFormat),
        (0x03, Error::InvalidQoS(3)),
    ] {
        let wire = [0x82, 7, 0, 1, 0, 0, 1, b'a', options];
        assert_eq!(
            decode(&wire, None).unwrap_err().to_string(),
            expected.to_string()
        );
        #[cfg(feature = "alloc")]
        {
            let mut input = bytes::BytesMut::from(&wire[..]);
            let owned = mqttbytes_v5::v5::Packet::read(&mut input, None).unwrap_err();
            let mut filter = bytes::Bytes::copy_from_slice(&wire[5..]);
            let standalone = mqttbytes_v5::v5::SubscribeFilter::read(&mut filter).unwrap_err();
            assert_eq!(owned.to_string(), expected.to_string());
            assert_eq!(standalone.to_string(), expected.to_string());
        }
    }
}

#[cfg(feature = "alloc")]
#[test]
fn malformed_v5_inputs_have_equivalent_borrowed_and_owned_errors() {
    let cases: &[&[u8]] = &[
        &[0x60, 0x02, 0x00, 0x01],          // MQTT-2.1.3-1: invalid PUBREL flags
        &[0x32, 0x04, 0x00, 0x01, b'a', 0], // missing packet identifier
        &[0x82, 0x03, 0x00, 0x00, 0],       // MQTT-2.2.1-2: zero packet identifier
        &[0x30, 0x04, 0x00, 0x01, 0, 0],    // MQTT-1.5.4-2: U+0000
        &[0xc0, 0x80, 0x00],                // MQTT-1.5.5-1: non-minimal remaining length
        &[0xf0, 0x02, 0x18, 0],             // MQTT-3.15.2.2.2: missing auth method
    ];
    for &wire in cases {
        let borrowed = decode(wire, None).unwrap_err();
        let mut input = bytes::BytesMut::from(wire);
        let owned = mqttbytes_v5::v5::Packet::read(&mut input, None).unwrap_err();
        assert_eq!(
            core::mem::discriminant(&borrowed),
            core::mem::discriminant(&owned)
        );
    }
}

#[test]
fn v5_publish_crosses_every_remaining_length_width_transactionally() {
    for (remaining, width) in [
        (127usize, 1usize),
        (128, 2),
        (16_383, 2),
        (16_384, 3),
        (2_097_151, 3),
        (2_097_152, 4),
    ] {
        let payload = vec![0x5a; remaining - 4];
        let packet = PacketRef::Publish(PublishRef {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: "a",
            pkid: None,
            payload: &payload,
            properties: PropertiesRef::empty(),
        });
        let required = packet.encoded_len().unwrap();
        assert_eq!(required - remaining, 1 + width);
        let mut wire = vec![0xa5; required];
        assert_eq!(packet.encode(&mut wire).unwrap(), required);
        let (decoded, remainder) = decode(&wire, None).unwrap();
        assert_eq!(remainder, []);
        assert_eq!(decoded.encoded_len().unwrap(), required);
        let mut short = vec![0xa5; required - 1];
        let original = short.clone();
        assert!(packet.encode(&mut short).is_err());
        assert_eq!(short, original);
    }
}

#[test]
fn every_v5_packet_class_roundtrips_without_allocator_api() {
    let user = [PropertyRef::UserProperty("key", "value")];
    let props = PropertiesRef::from_slice(&user);
    let will = LastWillRef {
        topic: "will/topic",
        message: b"bye",
        qos: QoS::AtLeastOnce,
        retain: true,
        properties: props,
    };
    roundtrip(PacketRef::Connect(ConnectRef {
        keep_alive: 30,
        client_id: "client",
        clean_start: true,
        properties: props,
        last_will: Some(will),
        auth: ConnectAuthRef::UsernamePassword {
            username: "user",
            password: b"secret",
        },
    }));
    roundtrip(PacketRef::Connect(ConnectRef {
        keep_alive: 30,
        client_id: "password-only",
        clean_start: true,
        properties: PropertiesRef::empty(),
        last_will: None,
        auth: ConnectAuthRef::Password {
            password: b"secret",
        },
    }));
    roundtrip(PacketRef::ConnAck(ConnAckRef {
        session_present: true,
        reason: 0,
        properties: props,
    }));
    let publish_props = [
        PropertyRef::UserProperty("k", "v"),
        PropertyRef::ContentType("application/octet-stream"),
    ];
    roundtrip(PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtLeastOnce,
        retain: false,
        topic: "a/b",
        pkid: Some(7),
        payload: b"payload",
        properties: PropertiesRef::from_slice(&publish_props),
    }));
    let ack = AckRef {
        pkid: 1,
        reason: 0,
        properties: PropertiesRef::empty(),
    };
    roundtrip(PacketRef::PubAck(ack));
    roundtrip(PacketRef::PubRec(ack));
    roundtrip(PacketRef::PubRel(ack));
    roundtrip(PacketRef::PubComp(ack));
    let filters = [SubscribeFilterRef {
        path: "a/+",
        qos: QoS::AtLeastOnce,
        nolocal: false,
        preserve_retain: true,
        retain_forward_rule: 0,
    }];
    roundtrip(PacketRef::Subscribe(SubscribeRef {
        pkid: 2,
        filters: SubscribeFiltersRef::from_slice(&filters),
        properties: props,
    }));
    let sub_reasons = [0u8, 1, 0x80];
    roundtrip(PacketRef::SubAck(ReasonAckRef {
        pkid: 2,
        reasons: ReasonCodesRef::from_slice(&sub_reasons),
        properties: props,
    }));
    let topics = ["a/+", "b/#"];
    roundtrip(PacketRef::Unsubscribe(UnsubscribeRef {
        pkid: 3,
        filters: TopicFiltersRef::from_slice(&topics),
        properties: props,
    }));
    let unsub_reasons = [0u8, 17];
    roundtrip(PacketRef::UnsubAck(ReasonAckRef {
        pkid: 3,
        reasons: ReasonCodesRef::from_slice(&unsub_reasons),
        properties: props,
    }));
    roundtrip(PacketRef::PingReq);
    roundtrip(PacketRef::PingResp);
    roundtrip(PacketRef::Disconnect(DisconnectRef {
        reason: 0,
        properties: PropertiesRef::empty(),
    }));
    let auth_props = [PropertyRef::AuthenticationMethod("SCRAM")];
    roundtrip(PacketRef::Auth(AuthRef {
        reason: 24,
        properties: PropertiesRef::from_slice(&auth_props),
    }));
}

#[test]
fn v5_preflight_errors_leave_destination_unchanged() {
    let invalid = [PropertyRef::TopicAlias(0)];
    let packet = PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"payload",
        properties: PropertiesRef::from_slice(&invalid),
    });
    let mut output = [0xA5; 64];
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
        properties: PropertiesRef::empty(),
    });
    assert!(matches!(
        packet.encoded_len(),
        Err(mqttbytes_v5::Error::MalformedPacket)
    ));
    assert!(matches!(
        packet.encode(&mut output),
        Err(mqttbytes_v5::Error::MalformedPacket)
    ));
    assert_eq!(output, original);

    let packet = PacketRef::Connect(ConnectRef {
        keep_alive: 30,
        client_id: "client",
        clean_start: true,
        properties: PropertiesRef::empty(),
        last_will: Some(LastWillRef {
            topic: "invalid/+",
            message: b"payload",
            qos: QoS::AtMostOnce,
            retain: false,
            properties: PropertiesRef::empty(),
        }),
        auth: ConnectAuthRef::None,
    });
    assert!(packet.encode(&mut output).is_err());
    assert_eq!(output, original);
}

#[cfg(feature = "alloc")]
#[test]
fn v5_owned_conversion_validates_public_packet_views() {
    let invalid_location = [PropertyRef::ContentType("x")];
    let packet = PacketRef::PubAck(AckRef {
        pkid: 1,
        reason: 0,
        properties: PropertiesRef::from_slice(&invalid_location),
    });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v5::Error::InvalidPropertyType(3))
    ));

    let duplicate = [
        PropertyRef::ReasonString("first"),
        PropertyRef::ReasonString("second"),
    ];
    let packet = PacketRef::PubAck(AckRef {
        pkid: 1,
        reason: 0,
        properties: PropertiesRef::from_slice(&duplicate),
    });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v5::Error::ProtocolError)
    ));

    let invalid_value = [PropertyRef::TopicAlias(0)];
    let packet = PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"",
        properties: PropertiesRef::from_slice(&invalid_value),
    });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v5::Error::TopicAliasInvalid)
    ));

    let packet = PacketRef::Auth(AuthRef {
        reason: 0x18,
        properties: PropertiesRef::empty(),
    });
    assert!(matches!(
        packet.to_owned(),
        Err(mqttbytes_v5::Error::ProtocolError)
    ));
}

#[test]
fn unknown_property_identifiers_preserve_the_wire_value() {
    use mqttbytes_v5::Error;

    fn assert_identifier(error: Error, expected: usize) {
        match error {
            Error::InvalidPropertyType(value) => {
                assert!(expected <= usize::from(u8::MAX));
                assert_eq!(usize::from(value), expected);
            }
            Error::InvalidPropertyIdentifier(value) => {
                assert!(expected > usize::from(u8::MAX));
                assert_eq!(value, expected);
            }
            other => panic!("expected invalid property identifier {expected}, got {other:?}"),
        }
    }

    for (identifier, encoded) in [
        (255, &[0xff, 1][..]),
        (256, &[0x80, 2][..]),
        (16_384, &[0x80, 0x80, 1][..]),
        (268_435_455, &[0xff, 0xff, 0xff, 0x7f][..]),
    ] {
        let len = u8::try_from(encoded.len()).unwrap();
        let mut wire = vec![0x30, 4 + len, 0, 1, b'a', len];
        wire.extend_from_slice(encoded);
        assert_identifier(decode(&wire, None).unwrap_err(), identifier);
        #[cfg(feature = "alloc")]
        {
            use bytes::BytesMut;
            use mqttbytes_v5::v5::Packet;

            let mut input = BytesMut::from(wire.as_slice());
            assert_identifier(Packet::read(&mut input, None).unwrap_err(), identifier);
        }
    }
}

fn subscribe_frame(path: &str, options: u8) -> Vec<u8> {
    let remaining = 2 + 1 + 2 + path.len() + 1;
    let mut frame = vec![
        0x82,
        u8::try_from(remaining).unwrap(),
        0,
        1,
        0,
        0,
        u8::try_from(path.len()).unwrap(),
    ];
    frame.extend_from_slice(path.as_bytes());
    frame.push(options);
    frame
}

#[test]
fn v5_shared_subscription_constraints_are_enforced() {
    // MQTT-4.8.2-1 and MQTT-4.8.2-2: ShareName and nested filter are required.
    for path in [
        "$share//a",
        "$share/group",
        "$share/group/",
        "$share/gr+oup/a",
        "$share/gr#oup/a",
    ] {
        assert!(matches!(
            decode(&subscribe_frame(path, 0), None),
            Err(mqttbytes_v5::Error::IncorrectPacketFormat)
        ));
    }

    // MQTT-3.8.3-4: No Local is a Protocol Error on a Shared Subscription.
    assert!(matches!(
        decode(&subscribe_frame("$share/group/a/+", 0x04), None),
        Err(mqttbytes_v5::Error::ProtocolError)
    ));

    let valid = subscribe_frame("$share/group/a/+", 0);
    let (PacketRef::Subscribe(decoded), remainder) = decode(&valid, None).unwrap() else {
        panic!("expected SUBSCRIBE");
    };
    assert_eq!(remainder, []);
    assert_eq!(
        decoded.filters.iter().next().unwrap().path,
        "$share/group/a/+"
    );

    for filter in [
        SubscribeFilterRef {
            path: "$share//a",
            qos: QoS::AtMostOnce,
            nolocal: false,
            preserve_retain: false,
            retain_forward_rule: 0,
        },
        SubscribeFilterRef {
            path: "$share/group",
            qos: QoS::AtMostOnce,
            nolocal: false,
            preserve_retain: false,
            retain_forward_rule: 0,
        },
        SubscribeFilterRef {
            path: "$share/gr+oup/a",
            qos: QoS::AtMostOnce,
            nolocal: false,
            preserve_retain: false,
            retain_forward_rule: 0,
        },
        SubscribeFilterRef {
            path: "$share/group/a/+",
            qos: QoS::AtMostOnce,
            nolocal: true,
            preserve_retain: false,
            retain_forward_rule: 0,
        },
    ] {
        let filters = [filter];
        let packet = PacketRef::Subscribe(SubscribeRef {
            pkid: 1,
            filters: SubscribeFiltersRef::from_slice(&filters),
            properties: PropertiesRef::empty(),
        });
        let mut output = [0xA5; 64];
        let original = output;
        let error = packet.encode(&mut output).unwrap_err();
        if filter.nolocal {
            assert!(matches!(error, mqttbytes_v5::Error::ProtocolError));
        } else {
            assert!(matches!(error, mqttbytes_v5::Error::IncorrectPacketFormat));
        }
        assert_eq!(output, original);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn shared_subscription_no_local_is_a_protocol_error_in_owned_readers_and_writers() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::{
        Error,
        v5::{Packet, SubscribeFilter},
    };

    let wire = subscribe_frame("$share/group/a/+", 4);
    let mut packet_bytes = BytesMut::from(wire.as_slice());
    assert!(matches!(
        Packet::read(&mut packet_bytes, None),
        Err(Error::ProtocolError)
    ));

    let mut fragment = Bytes::copy_from_slice(&wire[5..]);
    assert!(matches!(
        SubscribeFilter::read(&mut fragment),
        Err(Error::ProtocolError)
    ));

    let mut filter = SubscribeFilter::new("$share/group/a/+", QoS::AtMostOnce);
    filter.nolocal = true;
    let mut output = BytesMut::from(&b"kept"[..]);
    assert!(matches!(
        filter.write(&mut output),
        Err(Error::ProtocolError)
    ));
    assert_eq!(&output[..], b"kept");
}

#[test]
fn v5_auth_requires_authentication_method_except_for_success_without_properties() {
    use mqttbytes_v5::AuthReasonCode::{Continue, ReAuthenticate, Success};

    // MQTT-3.15.2.2.2: AUTH Continue or an AUTH property list requires a method.
    for (frame, expected) in [
        (b"\xf0\x02\x18\0".as_slice(), Continue),
        (b"\xf0\x02\x19\0", ReAuthenticate),
        (b"\xf0\x06\x18\x04\x1f\x00\x01x", Continue),
        (b"\xf0\x06\x00\x04\x1f\x00\x01x", Success),
    ] {
        assert!(matches!(
            decode(frame, None),
            Err(mqttbytes_v5::Error::MissingAuthenticationMethod(reason)) if reason == expected
        ));
        #[cfg(feature = "alloc")]
        assert!(matches!(
            mqttbytes_v5::v5::Packet::read(&mut bytes::BytesMut::from(frame), None),
            Err(mqttbytes_v5::Error::MissingAuthenticationMethod(reason)) if reason == expected
        ));
    }
    for frame in [b"\xf0\0".as_slice(), b"\xf0\x02\0\0"] {
        let (PacketRef::Auth(success), remainder) = decode(frame, None).unwrap() else {
            panic!("expected AUTH");
        };
        assert_eq!(success.reason, 0);
        assert!(success.properties.is_empty());
        assert_eq!(remainder, []);
        #[cfg(feature = "alloc")]
        {
            use mqttbytes_v5::v5::{Auth, AuthReasonCode, Packet};

            let mut input = bytes::BytesMut::from(frame);
            let expected = Auth::new(AuthReasonCode::Success, None);
            assert_eq!(
                Packet::read(&mut input, None).unwrap(),
                Packet::Auth(expected.clone())
            );
            assert!(input.is_empty());
            let header = mqttbytes_v5::check(frame.iter(), None).unwrap();
            assert_eq!(
                Auth::read(header, bytes::Bytes::from_static(frame)).unwrap(),
                expected
            );
        }
    }
    assert!(matches!(
        decode(b"\xf0\x03\0\0\xff", None),
        Err(mqttbytes_v5::Error::MalformedPacket)
    ));

    let valid = [0xf0, 0x06, 0x18, 0x04, 0x15, 0x00, 0x01, b'm'];
    assert!(matches!(decode(&valid, None), Ok((PacketRef::Auth(_), []))));

    let packet = PacketRef::Auth(AuthRef {
        reason: 0x18,
        properties: PropertiesRef::empty(),
    });
    let mut output = [0xA5; 16];
    let original = output;
    assert!(matches!(
        packet.encoded_len(),
        Err(mqttbytes_v5::Error::ProtocolError)
    ));
    assert!(matches!(
        packet.encode(&mut output),
        Err(mqttbytes_v5::Error::ProtocolError)
    ));
    assert_eq!(output, original);

    let success = PacketRef::Auth(AuthRef {
        reason: 0,
        properties: PropertiesRef::empty(),
    });
    assert_eq!(success.encoded_len().unwrap(), 2);
    assert_eq!(success.encode(&mut output).unwrap(), 2);
    assert_eq!(&output[..2], &[0xf0, 0x00]);
}

#[test]
fn duplicate_auth_properties_preserve_auth_protocol_error_context() {
    use mqttbytes_v5::AuthReasonCode::{Continue, ReAuthenticate, Success};

    for (frame, expected) in [
        (
            b"\xf0\x0a\x18\x08\x15\0\x01m\x15\0\x01m".as_slice(),
            Continue,
        ),
        (b"\xf0\x0a\x19\x08\x15\0\x01m\x15\0\x01m", ReAuthenticate),
        (b"\xf0\x0a\x00\x08\x15\0\x01m\x15\0\x01m", Success),
        (
            b"\xf0\x0e\x18\x0c\x15\0\x01m\x1f\0\x01x\x1f\0\x01y",
            Continue,
        ),
    ] {
        assert!(matches!(
            decode(frame, None),
            Err(mqttbytes_v5::Error::AuthProtocolError(reason)) if reason == expected
        ));
        #[cfg(feature = "alloc")]
        assert!(matches!(
            mqttbytes_v5::v5::Packet::read(&mut bytes::BytesMut::from(frame), None),
            Err(mqttbytes_v5::Error::AuthProtocolError(reason)) if reason == expected
        ));
    }
}

#[test]
fn auth_requires_a_complete_property_length_when_a_reason_is_present() {
    for frame in [
        b"\xf0\x01\0".as_slice(),
        b"\xf0\x01\x18",
        b"\xf0\x01\x19",
        b"\xf0\x02\x18\x80",
    ] {
        assert!(matches!(
            decode(frame, None),
            Err(mqttbytes_v5::Error::MalformedPacket)
        ));
        #[cfg(feature = "alloc")]
        assert!(matches!(
            mqttbytes_v5::v5::Packet::read(&mut bytes::BytesMut::from(frame), None),
            Err(mqttbytes_v5::Error::MalformedPacket)
        ));
    }
}

#[cfg(feature = "alloc")]
#[test]
fn owned_auth_success_encodes_empty_properties_with_the_compact_header() {
    use bytes::BytesMut;
    use mqttbytes_v5::{
        Error,
        v5::{Auth, AuthProperties, AuthReasonCode, Packet},
    };

    let shorthand = b"\xf0\0";
    for properties in [None, Some(AuthProperties::default())] {
        let auth = Auth::new(AuthReasonCode::Success, properties);
        assert_eq!(auth.size(), shorthand.len());
        let mut output = BytesMut::new();
        assert_eq!(auth.write(&mut output).unwrap(), shorthand.len());
        assert_eq!(output.as_ref(), shorthand);
        assert_eq!(
            Packet::read(&mut output, Some(2)).unwrap(),
            Packet::Auth(Auth::new(AuthReasonCode::Success, None))
        );
        assert!(output.is_empty());

        let packet = Packet::Auth(auth);
        assert_eq!(packet.size(), shorthand.len());
        let mut output = BytesMut::from(&b"kept"[..]);
        assert!(matches!(
            packet.write(&mut output, Some(1)),
            Err(Error::OutgoingPacketTooLarge {
                pkt_size: 2,
                max: 1
            })
        ));
        assert_eq!(output.as_ref(), b"kept");
        assert_eq!(packet.write(&mut output, Some(2)).unwrap(), shorthand.len());
        assert_eq!(&output[4..], shorthand);
    }
}

#[test]
fn invalid_publish_preflight_preserves_output_and_rejects_wire_input() {
    let properties = [PropertyRef::PayloadFormatIndicator(1)];
    let packet = PacketRef::Publish(PublishRef {
        dup: false,
        qos: QoS::AtMostOnce,
        retain: false,
        topic: "a",
        pkid: None,
        payload: b"\xff",
        properties: PropertiesRef::from_slice(&properties),
    });
    let mut destination = [0xa5; 16];
    // MQTT 5 §3.3.2.3.2 requires well-formed UTF-8 when PFI is 1.
    assert!(matches!(
        packet.encoded_len(),
        Err(mqttbytes_v5::Error::PayloadNotUtf8(_))
    ));
    assert!(matches!(
        packet.encode(&mut destination),
        Err(mqttbytes_v5::Error::PayloadNotUtf8(_))
    ));
    assert_eq!(destination, [0xa5; 16]);
    let wire = b"\x30\x07\x00\x01a\x02\x01\x01\xff";
    // Length-only preflight checks the wire fields without needing the payload.
    assert_eq!(
        mqttbytes_v5::borrowed::publish_encoded_len(
            "a",
            QoS::AtMostOnce,
            false,
            None,
            1,
            properties,
        )
        .unwrap(),
        wire.len()
    );
    assert!(matches!(
        decode(wire, None),
        Err(mqttbytes_v5::Error::PayloadNotUtf8(_))
    ));
}

#[test]
fn minimum_publish_size_accounts_for_the_topic_alias_and_property_length() {
    use mqttbytes_v5::{Error, borrowed::publish_minimum_encoded_len};

    const MAX_REMAINING_LENGTH: usize = 268_435_455;
    let full_topic_payload = MAX_REMAINING_LENGTH - 6;
    assert_eq!(
        publish_minimum_encoded_len("a", QoS::AtLeastOnce, true, Some(1), full_topic_payload, [])
            .unwrap(),
        MAX_REMAINING_LENGTH + 5
    );
    assert!(matches!(
        publish_minimum_encoded_len(
            "a",
            QoS::AtLeastOnce,
            true,
            Some(1),
            full_topic_payload + 1,
            []
        ),
        Err(Error::PayloadTooLong)
    ));

    // The Content Type takes 127 bytes. Adding the alias widens Property Length.
    let content_type = "x".repeat(124);
    let props = [PropertyRef::ContentType(&content_type)];
    let alias_only_payload = MAX_REMAINING_LENGTH - (2 + 2 + 2 + 127 + 3);
    assert_eq!(
        publish_minimum_encoded_len(
            "a/long/topic",
            QoS::ExactlyOnce,
            true,
            Some(2),
            alias_only_payload,
            props
        )
        .unwrap(),
        MAX_REMAINING_LENGTH + 5
    );
    assert!(matches!(
        publish_minimum_encoded_len(
            "a/long/topic",
            QoS::ExactlyOnce,
            true,
            Some(2),
            alias_only_payload + 1,
            props
        ),
        Err(Error::PayloadTooLong)
    ));
}

#[test]
fn minimum_publish_size_removes_an_existing_alias_only_when_a_topic_is_available() {
    use mqttbytes_v5::{Error, borrowed::publish_minimum_encoded_len};

    const MAX_REMAINING_LENGTH: usize = 268_435_455;
    let alias = PropertyRef::TopicAlias(1);
    let size = |topic: &str, payload_len| {
        publish_minimum_encoded_len(topic, QoS::AtMostOnce, false, None, payload_len, [alias])
    };
    assert_eq!(size("a", 0).unwrap(), 6);
    assert_eq!(size("", 0).unwrap(), 8);
    assert_eq!(
        size("a", MAX_REMAINING_LENGTH - 4).unwrap(),
        MAX_REMAINING_LENGTH + 5
    );
    assert!(matches!(
        size("a", MAX_REMAINING_LENGTH - 3),
        Err(Error::PayloadTooLong)
    ));

    // Removing the alias shrinks Property Length from two bytes to one.
    let content_type = "x".repeat(124);
    let properties = [PropertyRef::ContentType(&content_type), alias];
    assert_eq!(
        publish_minimum_encoded_len("a", QoS::AtMostOnce, false, None, 0, properties).unwrap(),
        3 + 3 + 1 + 127
    );
}

#[test]
fn compact_disconnect_preserves_reasons_and_properties_and_is_transactional() {
    use mqttbytes_v5::Error;

    for wire in [
        b"\xe0\0".as_slice(),
        b"\xe0\x01\x82",
        b"\xe0\x01\x99",
        b"\xe0\x06\x82\x04\x1f\0\x01x",
    ] {
        let (PacketRef::Disconnect(disconnect), []) = decode(wire, None).unwrap() else {
            panic!("expected DISCONNECT");
        };
        let len = disconnect.compact_encoded_len().unwrap();
        assert_eq!(len, wire.len());
        for available in 0..len {
            let mut out = [0xa5; 12];
            assert!(matches!(
                disconnect.encode_compact(&mut out[..available]),
                Err(Error::InsufficientCapacity { required, available: actual })
                    if required == len && actual == available
            ));
            assert_eq!(out, [0xa5; 12]);
        }
        for capacity in [len, 12] {
            let mut out = [0xa5; 12];
            assert_eq!(
                disconnect.encode_compact(&mut out[..capacity]).unwrap(),
                len
            );
            assert_eq!(&out[..len], wire);
            assert!(out[len..].iter().all(|&byte| byte == 0xa5));
        }
        if len == 3 {
            let packet = PacketRef::Disconnect(disconnect);
            assert_eq!(packet.encoded_len().unwrap(), 4);
            let mut out = [0xa5; 4];
            assert!(packet.encode(&mut out[..3]).is_err());
            assert_eq!(out, [0xa5; 4]);
            assert_eq!(packet.encode(&mut out).unwrap(), 4);
            assert_eq!(out, [0xe0, 2, disconnect.reason, 0]);
        }
    }

    let invalid = [PropertyRef::TopicAlias(1)];
    for disconnect in [
        DisconnectRef {
            reason: 1,
            properties: PropertiesRef::empty(),
        },
        DisconnectRef {
            reason: 0x82,
            properties: PropertiesRef::from_slice(&invalid),
        },
    ] {
        let mut out = [0xa5; 12];
        assert!(disconnect.compact_encoded_len().is_err());
        assert!(disconnect.encode_compact(&mut out).is_err());
        assert_eq!(out, [0xa5; 12]);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn bounded_disconnect_omits_only_the_empty_property_length() {
    use mqttbytes_v5::{
        Error,
        v5::{Disconnect, DisconnectProperties, DisconnectReasonCode, Packet},
    };

    let reason = DisconnectReasonCode::PayloadFormatInvalid;
    let empty = DisconnectProperties {
        session_expiry_interval: None,
        reason_string: None,
        user_properties: Vec::new(),
        server_reference: None,
    };
    for properties in [None, Some(empty.clone())] {
        let packet = Packet::Disconnect(Disconnect {
            reason_code: reason,
            properties,
        });
        let mut output = bytes::BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            packet.write(&mut output, Some(2)),
            Err(Error::OutgoingPacketTooLarge { .. })
        ));
        assert_eq!(&output[..], b"prefix");
        assert_eq!(packet.write(&mut output, Some(3)).unwrap(), 3);
        assert_eq!(&output[..], b"prefix\xe0\x01\x99");
        output.clear();
        assert_eq!(packet.write(&mut output, Some(4)).unwrap(), 4);
        assert_eq!(&output[..], b"\xe0\x02\x99\0");
    }

    let normal = Packet::Disconnect(Disconnect::new_with_properties(
        DisconnectReasonCode::NormalDisconnection,
        empty.clone(),
    ));
    let mut output = bytes::BytesMut::new();
    assert_eq!(normal.write(&mut output, Some(2)).unwrap(), 2);
    assert_eq!(&output[..], b"\xe0\0");

    let packet = Packet::Disconnect(Disconnect::new_with_properties(
        reason,
        DisconnectProperties {
            reason_string: Some("details".into()),
            ..empty
        },
    ));
    let mut output = bytes::BytesMut::new();
    assert!(matches!(
        packet.write(&mut output, Some(3)),
        Err(Error::OutgoingPacketTooLarge { .. })
    ));
    assert!(output.is_empty());
}

#[test]
fn invalid_publish_topics_and_connack_flags_take_precedence_over_property_errors() {
    use mqttbytes_v5::Error;

    for topic in [0, b'+', b'#'] {
        let wire = [0x30, 5, 0, 1, topic, 1, 0x7f];
        assert!(matches!(decode(&wire, None), Err(Error::MalformedPacket)));
    }
    let reserved_flags = b"\x20\x04\x02\x00\x01\x7f";
    assert!(matches!(
        decode(reserved_flags, None),
        Err(Error::IncorrectPacketFormat)
    ));
    let session_present_on_refusal = b"\x20\x04\x01\x80\x01\x7f";
    assert!(matches!(
        decode(session_present_on_refusal, None),
        Err(Error::ProtocolError)
    ));
    let trailing_byte = b"\x20\x04\0\0\0\xff";
    assert!(matches!(
        decode(trailing_byte, None),
        Err(Error::IncorrectPacketFormat)
    ));
}

#[test]
fn empty_publish_topic_requires_a_valid_alias_on_decode() {
    use mqttbytes_v5::Error;

    let valid = b"\x30\x07\0\0\x03\x23\0\x01!";
    let (PacketRef::Publish(publish), []) = decode(valid, None).unwrap() else {
        panic!("expected a PUBLISH with a Topic Alias");
    };
    assert_eq!(publish.topic, "");
    assert_eq!(publish.payload, b"!");

    let alias_zero = b"\x30\x06\0\0\x03\x23\0\0";
    assert!(matches!(
        decode(alias_zero, None),
        Err(Error::TopicAliasInvalid)
    ));
    let missing_alias = b"\x30\x05\0\0\x02\x01\0";
    assert!(matches!(
        decode(missing_alias, None),
        Err(Error::ProtocolError)
    ));
}

#[test]
fn successful_connack_requires_a_method_for_authentication_data() {
    use mqttbytes_v5::Error;

    for wire in [
        &b"\x20\x06\x00\x00\x03\x16\x00\x00"[..],
        &b"\x20\x07\x00\x00\x04\x16\x00\x01x"[..],
    ] {
        assert!(matches!(decode(wire, None), Err(Error::ProtocolError)));
        let data = [PropertyRef::AuthenticationData(&wire[8..])];
        let packet = PacketRef::ConnAck(ConnAckRef {
            session_present: false,
            reason: 0,
            properties: PropertiesRef::from_slice(&data),
        });
        let mut output = [0xa5; 32];
        assert!(matches!(packet.encoded_len(), Err(Error::ProtocolError)));
        assert!(matches!(
            packet.encode(&mut output),
            Err(Error::ProtocolError)
        ));
        assert_eq!(output, [0xa5; 32]);

        #[cfg(feature = "alloc")]
        {
            use bytes::BytesMut;
            use mqttbytes_v5::v5::{ConnectReturnCode, Packet};

            let mut frame = BytesMut::from(wire);
            assert!(matches!(
                Packet::read(&mut frame, None),
                Err(Error::ProtocolError)
            ));
            let mut frame = BytesMut::from(wire);
            frame[3] = 0x87;
            let Packet::ConnAck(mut connack) = Packet::read(&mut frame, None).unwrap() else {
                panic!("expected CONNACK");
            };
            connack.code = ConnectReturnCode::Success;
            let mut output = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                connack.write(&mut output),
                Err(Error::ProtocolError)
            ));
            assert!(matches!(
                Packet::ConnAck(connack).write(&mut output, None),
                Err(Error::ProtocolError)
            ));
            assert_eq!(&output[..], b"prefix");
        }
    }

    let data_before_method = b"\x20\x10\x00\x00\x0d\x16\x00\x01x\x15\x00\x06method";
    assert!(matches!(
        decode(data_before_method, None),
        Ok((PacketRef::ConnAck(_), []))
    ));

    let properties = [
        PropertyRef::AuthenticationMethod("method"),
        PropertyRef::AuthenticationData(b"x"),
    ];
    roundtrip(PacketRef::ConnAck(ConnAckRef {
        session_present: false,
        reason: 0,
        properties: PropertiesRef::from_slice(&properties),
    }));
}

#[test]
fn connack_refusal_can_carry_authentication_data_without_repeating_the_method() {
    // MQTT-4.12.0-4/-5 require the repeated method for successful CONNACKs.
    let wire = b"\x20\x07\x00\x87\x04\x16\x00\x01x";
    let (packet, remainder) = decode(wire, None).unwrap();
    let PacketRef::ConnAck(refused) = packet else {
        panic!("expected CONNACK");
    };
    assert_eq!(remainder, []);
    assert_eq!(refused.reason, 0x87);
    assert_eq!(
        refused.properties.iter().next(),
        Some(PropertyRef::AuthenticationData(b"x"))
    );
    roundtrip(PacketRef::ConnAck(refused));
}

#[cfg(feature = "alloc")]
#[test]
fn owned_connack_encoding_matches_borrowed_at_length_boundaries() {
    use bytes::BytesMut;
    use mqttbytes_v5::Error;

    for property_len in [124, 125, 127, 128] {
        let reason = "x".repeat(property_len - 3);
        let properties = [PropertyRef::ReasonString(&reason)];
        let packet = PacketRef::ConnAck(ConnAckRef {
            session_present: true,
            reason: 0,
            properties: PropertiesRef::from_slice(&properties),
        });
        let len = packet.encoded_len().unwrap();
        let mut wire = vec![0; len];
        packet.encode(&mut wire).unwrap();

        let owned = packet.to_owned().unwrap();
        let limit = u32::try_from(len).unwrap() - 1;
        let mut output = BytesMut::from(&b"kept"[..]);
        assert!(matches!(
            owned.write(&mut output, Some(limit)),
            Err(Error::OutgoingPacketTooLarge { pkt_size, max })
                if pkt_size == limit + 1 && max == limit
        ));
        assert_eq!(output.as_ref(), b"kept");
        assert_eq!(owned.write(&mut output, Some(limit + 1)).unwrap(), len);
        assert_eq!(&output[4..], &wire[..]);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn owned_handshake_preflight_validates_typed_fields_before_writing() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::{
        Error,
        v5::{Connect, ConnectAuth, ConnectProperties, LastWill, LastWillProperties, Packet},
    };

    let mut output = BytesMut::from(&b"kept"[..]);
    for properties in [
        ConnectProperties {
            receive_maximum: Some(0),
            ..ConnectProperties::new()
        },
        ConnectProperties {
            request_problem_info: Some(2),
            ..ConnectProperties::new()
        },
        ConnectProperties {
            authentication_data: Some(Bytes::from_static(b"data")),
            ..ConnectProperties::new()
        },
    ] {
        let connect = Connect {
            keep_alive: 0,
            client_id: "cid".into(),
            clean_start: true,
            properties: Some(properties),
        };
        assert!(matches!(
            connect.write(&None, &ConnectAuth::None, &mut output),
            Err(Error::ProtocolError)
        ));
        assert_eq!(output.as_ref(), b"kept");
    }

    let connect = Connect {
        keep_alive: 0,
        client_id: "cid".into(),
        clean_start: true,
        properties: None,
    };
    let will = LastWill::new(
        "will",
        vec![0xff],
        QoS::AtMostOnce,
        false,
        Some(LastWillProperties {
            delay_interval: None,
            payload_format_indicator: Some(1),
            message_expiry_interval: None,
            content_type: None,
            response_topic: None,
            correlation_data: None,
            user_properties: Vec::new(),
        }),
    );
    assert!(matches!(
        Packet::Connect(connect, Some(will), ConnectAuth::None).write(&mut output, None),
        Err(Error::PayloadNotUtf8(_))
    ));
    assert_eq!(output.as_ref(), b"kept");

    let mut wire = BytesMut::from(&b"\x20\x05\0\0\x02\x24\x01"[..]);
    let Packet::ConnAck(mut connack) = Packet::read(&mut wire, None).unwrap() else {
        panic!("expected CONNACK");
    };
    connack.properties.as_mut().unwrap().max_qos = Some(2);
    assert!(matches!(
        connack.write(&mut output),
        Err(Error::ProtocolError)
    ));
    assert_eq!(output.as_ref(), b"kept");
}

#[cfg(feature = "alloc")]
#[test]
fn last_will_fragment_checks_topic_and_declared_payload_format() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::v5::{LastWill, LastWillProperties};

    let cases: &[(&str, &[u8], &[u8], bool)] = &[
        ("", b"x", b"\0\x00\x00\x00\x01x", false),
        ("a/+", b"x", b"\0\x00\x03a/+\x00\x01x", false),
        ("a", b"\xff", b"\x02\x01\x01\x00\x01a\x00\x01\xff", true),
    ];
    for &(topic, payload, wire, utf8) in cases {
        let properties = utf8.then(|| LastWillProperties {
            delay_interval: None,
            payload_format_indicator: Some(1),
            message_expiry_interval: None,
            content_type: None,
            response_topic: None,
            correlation_data: None,
            user_properties: Vec::new(),
        });
        let will = LastWill::new(topic, payload, QoS::AtMostOnce, false, properties);
        let mut output = BytesMut::from(&b"kept"[..]);
        assert!(will.write(&mut output).is_err());
        assert_eq!(&output[..], b"kept");
        assert!(LastWill::read(4, &mut Bytes::from_static(wire)).is_err());
    }
}

#[cfg(feature = "alloc")]
#[test]
fn publish_without_a_topic_requires_an_alias_on_all_packet_paths() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::{
        Error,
        v5::{Packet, Publish},
    };
    let wire = b"\x30\x03\x00\x00\x00";
    let header = mqttbytes_v5::check(wire.iter(), None).unwrap();
    assert!(matches!(decode(wire, None), Err(Error::ProtocolError)));
    assert!(matches!(
        Publish::read(header, Bytes::from_static(wire)),
        Err(Error::ProtocolError)
    ));
    let mut output = BytesMut::from(&b"kept"[..]);
    let owned = Packet::Publish(Publish::new("", QoS::AtMostOnce, Bytes::new(), None));
    assert!(matches!(
        owned.write(&mut output, None),
        Err(Error::ProtocolError)
    ));
    assert_eq!(&output[..], b"kept");

    let invalid_topic = b"\x30\x06\x00\x03a/+\x00";
    assert!(matches!(
        decode(invalid_topic, None),
        Err(Error::MalformedPacket)
    ));
    let owned = Packet::Publish(Publish::new("a/+", QoS::AtMostOnce, Bytes::new(), None));
    assert!(matches!(
        owned.write(&mut output, None),
        Err(Error::MalformedPacket)
    ));
    assert_eq!(&output[..], b"kept");
}

#[test]
fn long_publish_topics_reject_wildcards_and_nul() {
    use mqttbytes_v5::Error;

    const PAYLOAD: &[u8] = b"123";
    fn packet(topic: &str) -> PacketRef<'_> {
        PacketRef::Publish(PublishRef {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            pkid: None,
            topic,
            payload: PAYLOAD,
            properties: PropertiesRef::empty(),
        })
    }
    let non_ascii_topic = "é/".repeat(64);
    roundtrip(packet(&non_ascii_topic));
    let topic = "a/".repeat(64);
    let mut valid_wire = vec![0; packet(&topic).encoded_len().unwrap()];
    packet(&topic).encode(&mut valid_wire).unwrap();
    assert!(decode(&valid_wire, None).is_ok());
    // Only the zero Property Length and payload follow the QoS 0 topic.
    let topic_offset = valid_wire.len() - topic.len() - 1 - PAYLOAD.len();
    for (offset, byte) in [(0, 0), (16, b'+'), (topic.len() - 1, b'#')] {
        let mut invalid_topic = topic.as_bytes().to_vec();
        invalid_topic[offset] = byte;
        let invalid_topic = core::str::from_utf8(&invalid_topic).unwrap();
        let mut wire = valid_wire.clone();
        wire[topic_offset + offset] = byte;
        assert!(matches!(decode(&wire, None), Err(Error::MalformedPacket)));

        let mut output = vec![0xa5; wire.len()];
        assert!(matches!(
            packet(invalid_topic).encode(&mut output),
            Err(Error::MalformedPacket)
        ));
        assert!(output.iter().all(|&byte| byte == 0xa5));

        #[cfg(feature = "alloc")]
        {
            use bytes::BytesMut;
            use mqttbytes_v5::v5::{Packet, Publish};

            let mut input = BytesMut::from(wire.as_slice());
            assert!(matches!(
                Packet::read(&mut input, None),
                Err(Error::MalformedPacket)
            ));
            let packet =
                Packet::Publish(Publish::new(invalid_topic, QoS::AtMostOnce, PAYLOAD, None));
            let mut output = BytesMut::from(&b"kept"[..]);
            assert!(matches!(
                packet.write(&mut output, None),
                Err(Error::MalformedPacket)
            ));
            assert_eq!(output.as_ref(), b"kept");
        }
    }
}

#[test]
fn frame_inspection_distinguishes_bad_flags_and_incomplete_payload() {
    use mqttbytes_v5::{Error, inspect};
    assert!(matches!(
        inspect(&[0x36, 90], None),
        Err(Error::MalformedPacket)
    ));
    assert!(matches!(
        inspect(&[0xc1, 90], None),
        Err(Error::IncorrectPacketFormat)
    ));
    assert!(matches!(
        inspect(&[0x30, 90], None),
        Err(Error::InsufficientBytes(90))
    ));
    assert!(matches!(
        inspect(&[0x30, 90], Some(64)),
        Err(Error::PayloadSizeLimitExceeded {
            pkt_size: 92,
            max: 64
        })
    ));
}

#[cfg(feature = "alloc")]
#[test]
fn owned_decode_retains_the_original_topic_payload_and_correlation_ranges() {
    use bytes::BytesMut;
    use mqttbytes_v5::v5::Packet;
    let mut stream = BytesMut::from(&b"\x30\x0d\x00\x01t\x05\x09\x00\x02\x00\xffdata\xc0\x00"[..]);
    let storage = stream.as_ptr();
    let Packet::Publish(publish) = Packet::read(&mut stream, None).unwrap() else {
        panic!("expected PUBLISH");
    };
    assert_eq!(publish.topic.as_ptr(), storage.wrapping_add(4));
    let correlation = publish.properties.unwrap().correlation_data.unwrap();
    assert_eq!(correlation.as_ptr(), storage.wrapping_add(9));
    assert_eq!(publish.payload.as_ptr(), storage.wrapping_add(11));
    assert_eq!(Packet::read(&mut stream, None).unwrap(), Packet::PingReq);
    assert_eq!(&correlation[..], b"\x00\xff");
    assert_eq!(&publish.payload[..], b"data");
}

#[test]
fn unsubscribe_validates_the_shared_filter_grammar_on_both_paths() {
    for filter in [
        "$share//sensor",
        "$share/+/sensor",
        "$share/group/",
        "$share/group/a#",
    ] {
        let entry = [filter];
        let packet = PacketRef::Unsubscribe(UnsubscribeRef {
            pkid: 1,
            filters: TopicFiltersRef::from_slice(&entry),
            properties: PropertiesRef::empty(),
        });
        let mut output = [0xa5; 64];
        assert!(matches!(
            packet.encoded_len(),
            Err(mqttbytes_v5::Error::IncorrectPacketFormat)
        ));
        assert!(packet.encode(&mut output).is_err());
        assert_eq!(output, [0xa5; 64]);

        // MQTT-4.8.2-1/-2 and §4.8.2.2 apply to the full shared filter.
        let mut wire = vec![
            0xa2,
            u8::try_from(5 + filter.len()).unwrap(),
            0,
            1,
            0,
            0,
            u8::try_from(filter.len()).unwrap(),
        ];
        wire.extend_from_slice(filter.as_bytes());
        assert!(matches!(
            decode(&wire, None),
            Err(mqttbytes_v5::Error::IncorrectPacketFormat)
        ));
    }

    let filters = ["$share/group/sensor/+", "$ordinary//sensor"];
    roundtrip(PacketRef::Unsubscribe(UnsubscribeRef {
        pkid: 1,
        filters: TopicFiltersRef::from_slice(&filters),
        properties: PropertiesRef::empty(),
    }));
}

#[cfg(feature = "alloc")]
#[test]
fn owned_unsubscribe_preserves_single_filter_capacity() {
    let mut input = bytes::BytesMut::from(&b"\xa2\x06\x00\x01\x00\x00\x01a"[..]);
    let mqttbytes_v5::v5::Packet::Unsubscribe(packet) =
        mqttbytes_v5::v5::Packet::read(&mut input, None).unwrap()
    else {
        panic!("expected UNSUBSCRIBE");
    };
    assert_eq!(packet.filters, ["a"]);
    assert_eq!(packet.filters.capacity(), 1);
}

#[cfg(feature = "alloc")]
#[test]
fn owned_size_limit_precedes_user_property_validation() {
    use bytes::BytesMut;
    use mqttbytes_v5::{
        Error,
        v5::{Packet, Publish, PublishProperties},
    };

    let packet = Packet::Publish(Publish::new(
        "sensor",
        QoS::AtMostOnce,
        bytes::Bytes::new(),
        Some(PublishProperties {
            user_properties: vec![("key\0".to_owned(), "value".repeat(1024))],
            ..PublishProperties::default()
        }),
    ));
    let size = u32::try_from(packet.size()).unwrap();
    let mut output = BytesMut::from(&b"prefix"[..]);
    assert!(matches!(
        packet.write(&mut output, Some(1024)),
        Err(Error::OutgoingPacketTooLarge { pkt_size, max: 1024 }) if pkt_size == size
    ));
    assert_eq!(&output[..], b"prefix");
    assert!(matches!(
        packet.write(&mut output, Some(size)),
        Err(Error::MalformedPacket)
    ));
    assert_eq!(&output[..], b"prefix");
}

#[cfg(feature = "alloc")]
#[test]
fn owned_unsubscribe_checks_every_filter_and_preserves_buffer_boundaries() {
    use bytes::BytesMut;
    use mqttbytes_v5::{
        Error,
        v5::{Packet, Unsubscribe, UnsubscribeProperties},
    };

    let mut packet = Unsubscribe {
        pkid: 1,
        filters: vec!["a/+".into(), "$share//sensor".into()],
        properties: Some(UnsubscribeProperties {
            user_properties: vec![("key".into(), "value".into())],
        }),
    };
    let mut output = BytesMut::from(&b"prefix"[..]);
    assert!(matches!(
        packet.write(&mut output),
        Err(Error::IncorrectPacketFormat)
    ));
    assert_eq!(&output[..], b"prefix");

    packet.filters[1] = "$share/group/sensor".into();
    let packet = Packet::Unsubscribe(packet);
    assert!(matches!(
        packet.write(&mut output, Some(u32::try_from(packet.size() - 1).unwrap())),
        Err(Error::OutgoingPacketTooLarge { .. })
    ));
    assert_eq!(&output[..], b"prefix");
    output.clear();
    packet.write(&mut output, None).unwrap();
    output.extend_from_slice(b"\xc0\0");
    assert_eq!(Packet::read(&mut output, None).unwrap(), packet);
    assert_eq!(&output[..], b"\xc0\0");

    let mut invalid = BytesMut::from(&b"\xa2\x09\0\x01\0\0\x01a\0\x01\xff\xc0\0"[..]);
    assert!(matches!(
        Packet::read(&mut invalid, None),
        Err(Error::TopicNotUtf8 { .. })
    ));
    assert_eq!(&invalid[..], b"\xc0\0");
}

#[cfg(feature = "alloc")]
#[test]
fn owned_publish_writes_payload_verbatim_and_keeps_structural_validation() {
    use bytes::BytesMut;
    use mqttbytes_v5::{
        Error,
        v5::{Packet, Publish, PublishProperties},
    };

    let mut publish = Publish::new(
        "a",
        QoS::AtMostOnce,
        b"\xff".as_slice(),
        Some(PublishProperties {
            payload_format_indicator: Some(1),
            ..Default::default()
        }),
    );
    let expected = b"\x30\x07\x00\x01a\x02\x01\x01\xff";
    let mut output = BytesMut::from(&b"prefix"[..]);
    assert_eq!(publish.encoded_len().unwrap(), expected.len());
    assert_eq!(publish.write(&mut output).unwrap(), expected.len());
    assert_eq!(&output[6..], expected);
    let packet = Packet::Publish(publish.clone());
    output.truncate(6);
    assert!(matches!(
        packet.write(&mut output, Some(8)),
        Err(Error::OutgoingPacketTooLarge { .. })
    ));
    assert_eq!(&output[..], b"prefix");

    #[cfg(feature = "codec")]
    {
        use mqttbytes_v5::v5::Codec;
        use tokio_util::codec::{Decoder, Encoder};

        let mut codec = Codec {
            max_incoming_size: None,
            max_outgoing_size: None,
        };
        codec.encode(packet, &mut output).unwrap();
        assert_eq!(&output[6..], expected);
        let Some(Packet::Publish(decoded)) =
            codec.decode(&mut BytesMut::from(&output[6..])).unwrap()
        else {
            panic!("expected an owned PUBLISH");
        };
        assert!(matches!(
            decoded.validate_payload_format(),
            Err(Error::PayloadNotUtf8(_))
        ));
        output.truncate(6);
    }

    let fixed_header = mqttbytes_v5::check(expected.iter(), None).unwrap();
    let decoded = Publish::read(fixed_header, bytes::Bytes::from_static(expected)).unwrap();
    assert_eq!(decoded.payload.as_ref(), b"\xff");
    assert!(matches!(
        decoded.validate_payload_format(),
        Err(Error::PayloadNotUtf8(_))
    ));

    publish
        .properties
        .as_mut()
        .unwrap()
        .payload_format_indicator = Some(2);
    assert!(publish.write(&mut output).is_err());
    assert_eq!(&output[..], b"prefix");
}

#[test]
fn inspect_rejects_ping_bodies_before_they_arrive() {
    use mqttbytes_v5::{Error, inspect};

    for first in [0xc0, 0xd0] {
        assert!(matches!(
            inspect(&[first], None),
            Err(Error::InsufficientBytes(1))
        ));
        for header in [&[first, 1][..], &[first, 0x80, 1][..]] {
            assert!(matches!(
                inspect(header, None),
                Err(Error::PayloadSizeIncorrect)
            ));
            assert!(matches!(
                decode(header, None),
                Err(Error::PayloadSizeIncorrect)
            ));
        }
    }
}

#[cfg(feature = "alloc")]
#[test]
fn standalone_property_lengths_distinguish_incomplete_and_invalid_prefixes() {
    use bytes::Bytes;
    use mqttbytes_v5::{Error, v5};

    #[track_caller]
    fn check<T>(read: fn(&mut Bytes) -> Result<Option<T>, Error>) {
        let continuation = [0x80; 4];
        for end in 0..4 {
            let prefix = &continuation[..end];
            let mut input = Bytes::copy_from_slice(prefix);
            assert!(matches!(read(&mut input), Err(Error::InsufficientBytes(1))));
            assert_eq!(input.as_ref(), prefix);
        }
        for invalid in [&continuation[..], &[0x80, 0]] {
            let mut input = Bytes::copy_from_slice(invalid);
            assert!(matches!(
                read(&mut input),
                Err(Error::MalformedRemainingLength)
            ));
            assert_eq!(input.as_ref(), invalid);
        }

        // The length is complete, but the property identifier is truncated.
        let mut input = Bytes::from_static(b"\x01\x80");
        assert!(matches!(read(&mut input), Err(Error::MalformedPacket)));
        assert_eq!(&input[..], b"\x01\x80");
    }

    check(v5::ConnectProperties::read);
    check(v5::LastWillProperties::read);
    check(v5::ConnAckProperties::read);
    check(v5::PublishProperties::read);
    check(v5::PubAckProperties::read);
    check(v5::PubRecProperties::read);
    check(v5::PubRelProperties::read);
    check(v5::PubCompProperties::read);
    check(v5::SubscribeProperties::read);
    check(v5::SubAckProperties::read);
    check(v5::UnsubscribeProperties::read);
    check(v5::UnsubAckProperties::read);
    check(v5::DisconnectProperties::extract);
    check(v5::AuthProperties::read);
}

#[cfg(feature = "alloc")]
#[test]
fn standalone_property_length_can_be_retried_without_consuming_the_payload() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::{Error, v5::PublishProperties};

    let mut input = Bytes::from_static(b"\x80");
    assert!(matches!(
        PublishProperties::read(&mut input),
        Err(Error::InsufficientBytes(1))
    ));
    // The 128-byte section contains a single Content Type with 125 bytes of text.
    let mut buffer = BytesMut::from(input.as_ref());
    buffer.extend_from_slice(b"\x01\x03\x00\x7d");
    buffer.extend_from_slice(&[b'a'; 125]);
    buffer.extend_from_slice(b"payload");
    let mut input = buffer.freeze();
    let properties = PublishProperties::read(&mut input).unwrap().unwrap();
    assert_eq!(properties.content_type.unwrap(), "a".repeat(125));
    assert_eq!(&input[..], b"payload");
}

#[test]
fn truncated_property_length_is_malformed_inside_a_complete_frame() {
    use mqttbytes_v5::Error;

    // The PINGREQ following the PUBLISH cannot supply the missing length byte.
    let wire = b"\x30\x04\0\x01t\x80\xc0\0";
    assert!(matches!(decode(wire, None), Err(Error::MalformedPacket)));
    #[cfg(feature = "alloc")]
    {
        let mut input = bytes::BytesMut::from(&wire[..]);
        assert!(matches!(
            mqttbytes_v5::v5::Packet::read(&mut input, None),
            Err(Error::MalformedPacket)
        ));
        assert_eq!(&input[..], b"\xc0\0");
    }
}

#[cfg(feature = "alloc")]
#[test]
fn standalone_property_read_is_transactional_and_preserves_shared_bytes() {
    use bytes::Bytes;
    use mqttbytes_v5::{Error, v5::PublishProperties};

    let mut wire = Bytes::from_static(b"\x13\x26\0\x01k\0\x01a\x09\0\x02ab\x26\0\x01k\0\x01b!");
    let expected_data = wire.slice(11..13);
    let properties = PublishProperties::read(&mut wire).unwrap().unwrap();
    assert_eq!(
        properties.user_properties,
        [("k".into(), "a".into()), ("k".into(), "b".into())]
    );
    let data = properties.correlation_data.unwrap();
    assert_eq!(&data[..], b"ab");
    assert_eq!(data.as_ptr(), expected_data.as_ptr());
    assert_eq!(&wire[..], b"!");

    let mut empty = Bytes::from_static(b"\0!");
    assert_eq!(PublishProperties::read(&mut empty).unwrap(), None);
    assert_eq!(&empty[..], b"!");

    let mut invalid = Bytes::from_static(b"\x0b\x26\0\x01k\0\x01a\x01\x01\x01\0!");
    let original = invalid.clone();
    assert!(matches!(
        PublishProperties::read(&mut invalid),
        Err(Error::ProtocolError)
    ));
    assert_eq!(invalid, original);
    assert_eq!(invalid.as_ptr(), original.as_ptr());
}

#[cfg(feature = "alloc")]
#[test]
fn owned_ping_reads_exactly_one_frame_and_rejects_a_body() {
    use bytes::BytesMut;
    use mqttbytes_v5::{Error, v5::Packet};

    let mut input = BytesMut::from(&b"\xc0\0\xd0\0"[..]);
    assert!(matches!(
        Packet::read(&mut input, Some(1)),
        Err(Error::PayloadSizeLimitExceeded {
            pkt_size: 2,
            max: 1
        })
    ));
    assert_eq!(&input[..], b"\xc0\0\xd0\0");
    assert_eq!(Packet::read(&mut input, Some(2)).unwrap(), Packet::PingReq);
    assert_eq!(&input[..], b"\xd0\0");
    assert_eq!(Packet::read(&mut input, Some(2)).unwrap(), Packet::PingResp);
    assert_eq!(&input[..], b"");

    for first in [0xc0, 0xd0] {
        let malformed = [first, 1, 42, 0xc0, 0];
        let mut input = BytesMut::from(malformed.as_slice());
        assert!(matches!(
            Packet::read(&mut input, None),
            Err(Error::PayloadSizeIncorrect)
        ));
        assert_eq!(&input[..], malformed);

        let flags = [first | 1, 0];
        let mut input = BytesMut::from(flags.as_slice());
        assert!(matches!(
            Packet::read(&mut input, None),
            Err(Error::IncorrectPacketFormat)
        ));
        assert_eq!(&input[..], flags);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn compact_owned_acknowledgements_validate_before_writing() {
    use bytes::BytesMut;
    use mqttbytes_v5::{
        Error,
        v5::{Packet, PubAck, PubAckProperties, PubComp, PubRec, PubRel},
    };

    let pkid = 0x1234;
    for (packet, first) in [
        (Packet::PubAck(PubAck::new(pkid, None)), 0x40),
        (Packet::PubRec(PubRec::new(pkid, None)), 0x50),
        (Packet::PubRel(PubRel::new(pkid, None)), 0x62),
        (Packet::PubComp(PubComp::new(pkid, None)), 0x70),
    ] {
        let mut output = BytesMut::from(&b"kept"[..]);
        assert!(matches!(
            packet.write(&mut output, Some(3)),
            Err(Error::OutgoingPacketTooLarge {
                pkt_size: 4,
                max: 3
            })
        ));
        assert_eq!(&output[..], b"kept");
        assert_eq!(packet.write(&mut output, Some(4)).unwrap(), 4);
        assert_eq!(&output[4..], [first, 2, 0x12, 0x34]);
    }

    let mut output = BytesMut::from(&b"kept"[..]);
    assert!(matches!(
        PubAck::new(0, None).write(&mut output),
        Err(Error::PacketIdZero)
    ));
    assert_eq!(&output[..], b"kept");

    let properties = PubAckProperties {
        reason_string: None,
        user_properties: Vec::new(),
    };
    assert_eq!(
        PubAck::new(pkid, Some(properties))
            .write(&mut output)
            .unwrap(),
        6
    );
    assert_eq!(&output[4..], [0x40, 4, 0x12, 0x34, 0, 0]);
}

#[cfg(feature = "alloc")]
#[test]
fn standalone_publish_acks_validate_compact_and_extended_frames() {
    use bytes::{Bytes, BytesMut};
    use mqttbytes_v5::{
        Error, FixedHeader,
        v5::{Packet, PubAck, PubComp, PubRec, PubRel},
    };

    for (first, reason) in [(0x40, 0x10), (0x50, 0x10), (0x62, 0x92), (0x70, 0x92)] {
        let read = |header, frame| match first {
            0x40 => PubAck::read(header, frame).map(Packet::PubAck),
            0x50 => PubRec::read(header, frame).map(Packet::PubRec),
            0x62 => PubRel::read(header, frame).map(Packet::PubRel),
            _ => PubComp::read(header, frame).map(Packet::PubComp),
        };
        // A 121-byte Reason String takes the Remaining Length to 128.
        let mut long = vec![first, 0x80, 1, 0x12, 0x34, reason, 124, 0x1f, 0, 121];
        long.extend([b'x'; 121]);
        for wire in [
            long,
            vec![first, 2, 0x12, 0x34],
            vec![first, 3, 0x12, 0x34, reason],
            vec![first, 4, 0x12, 0x34, 0, 0],
            vec![first, 8, 0x12, 0x34, reason, 4, 0x1f, 0, 1, b'x'],
        ] {
            let header = mqttbytes_v5::check(wire.iter(), None).unwrap();
            let expected = decode(&wire, None).unwrap().0.to_owned().unwrap();
            let mut input = BytesMut::from(wire.as_slice());
            assert_eq!(Packet::read(&mut input, None).unwrap(), expected);
            assert!(input.is_empty());
            assert_eq!(read(header, Bytes::from(wire)).unwrap(), expected);
        }

        let header = FixedHeader::new(first, 1, 2);
        let frame = Bytes::from(vec![first, 2, 0, 1]);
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
        assert!(matches!(
            read(header, Bytes::from(vec![first, 2, 0, 1, 0])),
            Err(Error::IncorrectPacketFormat)
        ));
        for wire in [
            vec![first | 1, 2, 0, 1],
            vec![first, 3, 0, 1, 0xff],
            vec![first, 5, 0, 1, 0, 0, 1],
            vec![first, 5, 0, 1, 0, 1, 0x1f],
        ] {
            let expected = decode(&wire, None).unwrap_err();
            let header = FixedHeader::new(wire[0], 1, usize::from(wire[1]));
            assert_eq!(
                read(header, Bytes::from(wire)).unwrap_err().to_string(),
                expected.to_string()
            );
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
