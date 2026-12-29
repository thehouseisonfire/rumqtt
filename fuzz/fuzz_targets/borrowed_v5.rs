#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let seed;
    let data = if let Some(hex) = data.strip_prefix(b"hex:") {
        seed = decode_hex(hex);
        seed.as_slice()
    } else {
        data
    };
    construct_and_encode(data);
    let decoded = mqttbytes_v5::borrowed::decode(data, None);
    let mut owned_input = bytes::BytesMut::from(data);
    let owned = mqttbytes_v5::v5::Packet::read(&mut owned_input, None).and_then(|packet| {
        if let mqttbytes_v5::v5::Packet::Publish(publish) = &packet {
            publish.validate_payload_format()?;
        }
        Ok(packet)
    });
    if let Ok((packet, remainder)) = decoded {
        let owned = owned.expect("owned decoding must accept borrowed-valid input");
        assert_eq!(packet.to_owned().unwrap(), owned);
        assert_eq!(owned_input.as_ref(), remainder);
        let length = packet.encoded_len().expect("decoded packets are encodable");
        let mut output = vec![0u8; length];
        assert_eq!(
            packet
                .encode(&mut output)
                .expect("sized output is sufficient"),
            length
        );
        match packet {
            mqttbytes_v5::borrowed::PacketRef::Publish(value) => {
                value.properties.iter().for_each(drop);
            }
            mqttbytes_v5::borrowed::PacketRef::Subscribe(value) => {
                value.filters.iter().for_each(drop);
            }
            mqttbytes_v5::borrowed::PacketRef::SubAck(value)
            | mqttbytes_v5::borrowed::PacketRef::UnsubAck(value) => {
                value.reasons.iter().for_each(drop);
            }
            mqttbytes_v5::borrowed::PacketRef::Unsubscribe(value) => {
                value.filters.iter().for_each(drop);
            }
            _ => {}
        }
        let mut owned_output = bytes::BytesMut::new();
        assert_eq!(owned.write(&mut owned_output, None).unwrap(), length);
        // Owned models group properties by type. Repeated properties of a
        // given type retain wire order, and cross-type ordering is immaterial.
        let roundtrip = mqttbytes_v5::v5::Packet::read(&mut owned_output, None).unwrap();
        assert_eq!(owned, roundtrip);
    } else if let (Err(borrowed), Err(owned)) = (decoded, owned) {
        let borrowed = core::mem::discriminant(&borrowed);
        let owned = core::mem::discriminant(&owned);
        // The owned compatibility API historically wraps invalid topic aliases
        // in a DISCONNECT protocol-violation error.
        if borrowed != core::mem::discriminant(&mqttbytes_v5::Error::TopicAliasInvalid) {
            assert_eq!(borrowed, owned);
        }
    } else {
        panic!("borrowed and owned decoders disagree");
    }
});

fn decode_hex(input: &[u8]) -> Vec<u8> {
    input
        .chunks_exact(2)
        .map(|pair| (digit(pair[0]) << 4) | digit(pair[1]))
        .collect()
}

fn digit(value: u8) -> u8 {
    match value {
        b'0'..=b'9' => value - b'0',
        b'a'..=b'f' => value - b'a' + 10,
        b'A'..=b'F' => value - b'A' + 10,
        _ => 0,
    }
}

fn construct_and_encode(data: &[u8]) {
    use mqttbytes_v5::{
        QoS,
        borrowed::{PacketRef, PublishRef, decode},
    };

    let Some((&flags, input)) = data.split_first() else {
        return;
    };
    let qos = match flags % 3 {
        0 => QoS::AtMostOnce,
        1 => QoS::AtLeastOnce,
        _ => QoS::ExactlyOnce,
    };
    let topic_length = usize::from(flags >> 2).min(input.len());
    let (topic, payload) = input.split_at(topic_length);
    let Ok(topic) = core::str::from_utf8(topic) else {
        return;
    };
    let values = [
        mqttbytes_v5::borrowed::PropertyRef::TopicAlias(u16::from(flags)),
        mqttbytes_v5::borrowed::PropertyRef::PayloadFormatIndicator(flags >> 6),
    ];
    let packet = PacketRef::Publish(PublishRef {
        dup: flags & 8 != 0,
        retain: flags & 4 != 0,
        qos,
        topic,
        pkid: (flags & 2 != 0).then_some(u16::from(flags >> 4)),
        payload,
        properties: mqttbytes_v5::borrowed::PropertiesRef::from_slice(&values),
    });
    let mut short = [0xa5; 1];
    assert!(packet.encode(&mut short).is_err());
    assert_eq!(short, [0xa5; 1]);
    if let Ok(size) = packet.encoded_len() {
        let mut bytes = vec![0; size];
        assert_eq!(packet.encode(&mut bytes).unwrap(), size);
        assert!(decode(&bytes, None).is_ok());
    }
}
