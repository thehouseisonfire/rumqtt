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
    let decoded = mqttbytes_v4::borrowed::decode(data, usize::MAX);
    let mut owned_input = bytes::BytesMut::from(data);
    let owned = mqttbytes_v4::v4::Packet::read(&mut owned_input, usize::MAX);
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
            mqttbytes_v4::borrowed::PacketRef::Subscribe(value) => {
                value.filters.iter().for_each(drop);
            }
            mqttbytes_v4::borrowed::PacketRef::SubAck(value) => {
                value.return_codes.iter().for_each(drop);
            }
            mqttbytes_v4::borrowed::PacketRef::Unsubscribe(value) => {
                value.topics.iter().for_each(drop);
            }
            _ => {}
        }
        let mut owned_output = bytes::BytesMut::new();
        assert_eq!(owned.write(&mut owned_output, usize::MAX).unwrap(), length);
        assert_eq!(owned_output.as_ref(), output);
    } else if let (Err(borrowed), Err(owned)) = (decoded, owned) {
        assert_eq!(
            core::mem::discriminant(&borrowed),
            core::mem::discriminant(&owned)
        );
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
    use mqttbytes_v4::{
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

    let packet = PacketRef::Publish(PublishRef {
        dup: flags & 8 != 0,
        retain: flags & 4 != 0,
        qos,
        topic,
        pkid: (flags & 2 != 0).then_some(u16::from(flags >> 4)),
        payload,
    });
    let mut short = [0xa5; 1];
    assert!(packet.encode(&mut short).is_err());
    assert_eq!(short, [0xa5; 1]);
    if let Ok(size) = packet.encoded_len() {
        let mut bytes = vec![0; size];
        assert_eq!(packet.encode(&mut bytes).unwrap(), size);
        assert!(decode(&bytes, usize::MAX).is_ok());
    }
}
