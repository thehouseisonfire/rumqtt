use mqttbytes::*;
use std::{ptr, slice};

// Start from independent wire fixtures. Compare both the canonical encoding
// and the lossless owned wire view, including compact MQTT 5 encodings.
fn round_trip(version: u8, wire: &[u8]) {
    let mut expected = vec![0; wire.len() + 5];
    let size = if version == 4 {
        mqttbytes_v4::decode(wire, usize::MAX)
            .unwrap()
            .0
            .encode(&mut expected)
            .unwrap()
    } else {
        mqttbytes_v5::decode(wire, None)
            .unwrap()
            .0
            .encode(&mut expected)
            .unwrap()
    };
    expected.truncate(size);
    let mut packet = ptr::null_mut();
    let mut fields = MqttFields::default();
    let mut original = MqttBytes::default();
    let mut input = [wire, &[0xc0, 0]].concat();
    // SAFETY: the input is live through decode and views are used before free.
    unsafe {
        let result = mqttbytes_decode(
            version,
            input.as_slice().into(),
            wire.len(),
            &raw mut packet,
        );
        assert_eq!(
            result,
            MqttResult {
                status: MQTTBYTES_OK,
                size: wire.len()
            },
            "{wire:x?}"
        );
        input.fill(0);
        assert_eq!(
            mqttbytes_packet_get(packet, &raw mut fields, &raw mut original),
            result
        );
        assert_eq!(slice::from_raw_parts(original.data, original.len), wire);
        assert_eq!((fields.version, fields.kind), (version, wire[0] >> 4));
        assert_eq!(
            mqttbytes_encoded_len(&raw const fields),
            MqttResult { status: 0, size }
        );
        let mut output = vec![0xa5; size + 1];
        assert_eq!(
            mqttbytes_encode(&raw const fields, output.as_mut_ptr(), size - 1),
            MqttResult {
                status: MQTTBYTES_NO_SPACE,
                size
            }
        );
        assert!(output.iter().all(|&b| b == 0xa5));
        assert_eq!(
            mqttbytes_encode(&raw const fields, output.as_mut_ptr(), output.len()),
            MqttResult { status: 0, size }
        );
        assert_eq!(output[size], 0xa5);
        assert_eq!(&output[..size], expected);
        mqttbytes_packet_free(packet);
    }
}

fn fixture(version: u8, first: u8, body: &[u8]) {
    assert!(body.len() < 128);
    let wire = [&[first, u8::try_from(body.len()).unwrap()][..], body].concat();
    round_trip(version, &wire);
}

#[test]
fn every_packet_in_both_directions() {
    for v in [4, 5] {
        for first in [0x40, 0x50, 0x62, 0x70] {
            fixture(v, first, &[0xff, 0xff]);
        }
        for first in [0xc0, 0xd0, 0xe0] {
            fixture(v, first, &[]);
        }
    }
    fixture(
        4,
        0x10,
        b"\0\x04MQTT\x04\xee\0\x3c\0\0\0\x01w\0\x02\0\xff\0\0\0\0",
    );
    fixture(4, 0x20, &[1, 0]);
    fixture(4, 0x3d, b"\0\x01t\0\x02\0\xff");
    fixture(4, 0x82, b"\0\x01\0\x01#\x01\0\x01+\x02");
    fixture(4, 0x90, &[0, 1, 0, 1, 2, 128]);
    fixture(4, 0xa2, b"\0\x01\0\x01#\0\x01+");
    fixture(4, 0xb0, &[0, 1]);
    fixture(5, 0x10, b"\0\x04MQTT\x05\x42\0\0\0\0\0\0\0");
    fixture(5, 0x20, &[1, 0, 0]);
    fixture(5, 0x3b, b"\0\x01t\x12\x34\0\0\xff");
    fixture(5, 0x82, b"\0\x01\x02\x0b\x01\0\x01#\x2d\0\x01+\x02");
    fixture(5, 0x90, &[0, 1, 0, 0, 1, 2, 128]);
    fixture(5, 0xa2, b"\0\x01\0\0\x01#\0\x01+");
    fixture(5, 0xb0, &[0, 1, 0, 0, 17]);
    fixture(5, 0xf0, &[]);
    fixture(5, 0xe0, &[0x82]);
    fixture(5, 0x40, &[0, 1, 0x10]);
}

#[test]
fn every_property_with_order_duplicates_and_binary_preserved() {
    // CONNECT properties and Will properties, username and binary password.
    fixture(5,0x10,b"\0\x04MQTT\x05\xee\0\x3c\x04\x17\x01\x19\x01\0\0\x05\x18\0\0\0\x05\0\x01w\0\x02\0\xff\0\0\0\x01\xff");
    let connack = &[
        17, 0xff, 0xff, 0xff, 0xff, 33, 0xff, 0xff, 36, 1, 37, 0, 39, 0, 0, 0, 100, 18, 0, 1, b'a',
        34, 0, 0, 31, 0, 0, 40, 0, 41, 1, 42, 0, 19, 0, 42, 26, 0, 1, b'b', 28, 0, 1, b'c', 21, 0,
        1, b'm', 22, 0, 2, 0, 0xff,
    ];
    fixture(
        5,
        0x20,
        &[&[0, 0, u8::try_from(connack.len()).unwrap()][..], connack].concat(),
    );
    let publish = &[
        1, 0, 2, 0, 0, 0, 60, 35, 0, 1, 8, 0, 1, b'r', 9, 0, 2, 0xff, 0, 38, 0, 1, b'k', 0, 0, 11,
        1, 3, 0, 0, 38, 0, 1, b'k', 0, 0, 11, 0xff, 0xff, 0xff, 0x7f,
    ];
    fixture(
        5,
        0x30,
        &[
            &[0, 0, u8::try_from(publish.len()).unwrap()][..],
            publish,
            &[0, 0xff],
        ]
        .concat(),
    );
}

#[test]
fn legal_reasons_including_broker_only_codes() {
    for code in 0..=5 {
        fixture(4, 0x20, &[0, code]);
    }
    for code in [
        0, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 140, 144, 149, 151, 153, 154,
        155, 156, 157, 159,
    ] {
        fixture(5, 0x20, &[0, code, 0]);
    }
    for code in [0, 16, 128, 131, 135, 144, 145, 151, 153] {
        for first in [0x40, 0x50] {
            fixture(5, first, &[0, 1, code, 3, 31, 0, 0]);
        }
    }
    for first in [0x62, 0x70] {
        fixture(5, first, &[0, 1, 146, 0]);
    }
    fixture(
        5,
        0x90,
        &[
            0, 1, 0, 0, 1, 2, 128, 131, 135, 143, 145, 151, 158, 161, 162,
        ],
    );
    fixture(5, 0xb0, &[0, 1, 0, 0, 17, 128, 131, 135, 143, 145]);
    for code in [0, 4, 128, 129, 130, 131, 135, 137, 139, 141, 142, 143, 144]
        .into_iter()
        .chain(147..=162)
    {
        fixture(5, 0xe0, &[code, 0]);
    }
    for code in [0, 24, 25] {
        fixture(5, 0xf0, &[code, 4, 21, 0, 1, b'm']);
    }
}

#[test]
fn framing_is_bounded_even_before_body_arrives() {
    for version in [4, 5] {
        let wire = &[0x30, 0x80, 1, 0, 1, b't'];
        for (prefix, needed) in [2, 1, 1, 128, 127, 126, 125].into_iter().enumerate() {
            let input = wire[..prefix].into();
            let mut packet = ptr::null_mut();
            unsafe {
                let expected = MqttResult {
                    status: MQTTBYTES_INCOMPLETE,
                    size: needed,
                };
                assert_eq!(mqttbytes_inspect(version, input, 131), expected);
                assert_eq!(
                    mqttbytes_decode(version, input, 131, &raw mut packet),
                    expected
                );
                assert!(packet.is_null());
            }
        }
        for (header, size) in [
            (&wire[..3], 131),
            (&[0x30, 255, 255, 255, 127][..], 268_435_460),
        ] {
            assert_eq!(
                unsafe { mqttbytes_inspect(version, header.into(), size - 1) },
                MqttResult {
                    status: MQTTBYTES_SIZE_LIMIT,
                    size
                }
            );
        }
        for wire in [
            &[0x30, 128, 0][..],
            &[0x30, 255, 255, 255, 255],
            &[0x30, 2, 0, 9],
            &[0xc1, 0],
        ] {
            let mut packet = ptr::null_mut();
            let status =
                unsafe { mqttbytes_decode(version, wire.into(), 0, &raw mut packet) }.status;
            assert!(!matches!(status, MQTTBYTES_OK | MQTTBYTES_INCOMPLETE));
            assert!(packet.is_null());
        }
    }
}

#[test]
fn invalid_properties_and_lengths_do_not_escape_the_first_frame() {
    for body in [
        &[0, 1, b't', 1, 255][..],
        &[0, 1, b't', 1, 128],
        &[0, 1, b't', 1, 3],
        &[0, 1, b't', 4, 1, 0, 1, 1],
    ] {
        let data = [
            &[0x30, u8::try_from(body.len()).unwrap()][..],
            body,
            &[0xc0, 0],
        ]
        .concat();
        let status =
            unsafe { mqttbytes_visit(5, data.as_slice().into(), 0, None, ptr::null_mut()) }.status;
        assert!(!matches!(status, MQTTBYTES_OK | MQTTBYTES_INCOMPLETE));
    }
}

#[test]
fn size_boundaries_and_collection_limits() {
    for version in [4, 5] {
        for length in [127, 128, 16_383, 16_384, 65_535] {
            let data = vec![b'x'; length];
            let f = MqttFields {
                version,
                kind: MQTTBYTES_PUBLISH,
                topic: data.as_slice().into(),
                ..MqttFields::default()
            };
            let mut wire = vec![0; length + 10];
            let result = unsafe { mqttbytes_encode(&raw const f, wire.as_mut_ptr(), wire.len()) };
            assert_eq!(result.status, 0);
            round_trip(version, &wire[..result.size]);
        }
    }
    let mut f = MqttFields {
        version: 5,
        kind: MQTTBYTES_PUBLISH,
        topic: "t".into(),
        ..MqttFields::default()
    };
    f.property_count = usize::MAX;
    assert_eq!(
        unsafe { mqttbytes_encoded_len(&raw const f) }.status,
        MQTTBYTES_ITEM_LIMIT
    );
    f.property_count = 0;
    f.topic.len = 65536;
    assert_eq!(
        unsafe { mqttbytes_encoded_len(&raw const f) }.status,
        MQTTBYTES_INVALID_LENGTH
    );
    f.topic = "t".into();
    f.payload.len = usize::MAX;
    assert_eq!(
        unsafe { mqttbytes_encoded_len(&raw const f) }.status,
        MQTTBYTES_INVALID_LENGTH
    );
    let mut wire = vec![0x90, 0x83, 0x80, 4, 0, 1, 0];
    wire.resize(7 + MQTTBYTES_MAX_ITEMS + 1, 0);
    assert_eq!(
        unsafe { mqttbytes_visit(5, wire.as_slice().into(), 0, None, ptr::null_mut()) }.status,
        MQTTBYTES_ITEM_LIMIT
    );
}

#[test]
fn property_limit_applies_to_owned_and_scoped_decoding() {
    // One Subscription Identifier with value 1 uses two bytes. At the cap
    // and immediately above it, both variable-byte lengths use three bytes.
    for count in [MQTTBYTES_MAX_ITEMS, MQTTBYTES_MAX_ITEMS + 1] {
        let mut wire = vec![0x30];
        let mut length = [0; 3];
        let mut append_length = |wire: &mut Vec<u8>, value| {
            let mut cursor = mqttbytes_core::WriteCursor::new(&mut length);
            assert_eq!(
                mqttbytes_core::write_remaining_length(&mut cursor, value).unwrap(),
                3
            );
            wire.extend_from_slice(&length);
        };
        append_length(&mut wire, 6 + 2 * count);
        wire.extend_from_slice(&[0, 1, b't']);
        append_length(&mut wire, 2 * count);
        wire.extend_from_slice(&[11, 1].repeat(count));
        let input = wire.as_slice().into();
        let mut handle = ptr::null_mut();
        let expected = if count == MQTTBYTES_MAX_ITEMS {
            MQTTBYTES_OK
        } else {
            MQTTBYTES_ITEM_LIMIT
        };
        unsafe {
            assert_eq!(
                mqttbytes_visit(5, input, 0, None, ptr::null_mut()).status,
                expected
            );
            assert_eq!(
                mqttbytes_decode(5, input, 0, &raw mut handle).status,
                expected
            );
            assert_eq!(handle.is_null(), expected != MQTTBYTES_OK);
            mqttbytes_packet_free(handle);
        }
    }
}
