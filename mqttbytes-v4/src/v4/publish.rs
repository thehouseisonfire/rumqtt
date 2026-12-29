use super::{
    BufMut, BytesMut, Error, FixedHeader, QoS, fmt, len_len, qos, read_mqtt_bytes, read_u16,
    transactional_write, write_mqtt_bytes, write_remaining_length,
};
use alloc::{string::String, vec::Vec};
use bytes::{Buf, Bytes};

/// Publish packet
#[derive(Clone, Eq)]
pub struct Publish {
    pub dup: bool,
    pub qos: QoS,
    pub retain: bool,
    pub topic: Bytes,
    pub pkid: u16,
    pub payload: Bytes,
    /// Local identity assigned by a manual-ACK receiver. Leave this as `None`
    /// when building a packet. Encoding and packet equality ignore it.
    pub delivery_id: Option<core::num::NonZeroU64>,
}

// Compare the MQTT packet independently of the receiving client's metadata.
impl PartialEq for Publish {
    fn eq(&self, other: &Self) -> bool {
        self.dup == other.dup
            && self.qos == other.qos
            && self.retain == other.retain
            && self.pkid == other.pkid
            && self.topic == other.topic
            && self.payload == other.payload
    }
}

impl Publish {
    pub fn new<S: Into<String>, P: Into<Vec<u8>>>(topic: S, qos: QoS, payload: P) -> Self {
        let topic = topic.into();
        Self {
            dup: false,
            qos,
            retain: false,
            pkid: 0,
            delivery_id: None,
            topic: Bytes::from(topic.into_bytes()),
            payload: Bytes::from(payload.into()),
        }
    }

    pub fn from_bytes<S: Into<String>>(topic: S, qos: QoS, payload: Bytes) -> Self {
        let topic = topic.into();
        Self {
            dup: false,
            qos,
            retain: false,
            pkid: 0,
            delivery_id: None,
            topic: Bytes::from(topic.into_bytes()),
            payload,
        }
    }

    fn len(&self) -> usize {
        let len = 2 + self.topic.len() + self.payload.len();
        if self.qos != QoS::AtMostOnce && self.pkid != 0 {
            len + 2
        } else {
            len
        }
    }

    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, mut bytes: Bytes) -> Result<Self, Error> {
        let qos = qos((fixed_header.byte1 & 0b0110) >> 1)?;
        let dup = (fixed_header.byte1 & 0b1000) != 0;
        let retain = (fixed_header.byte1 & 0b0001) != 0;
        if qos == QoS::AtMostOnce && dup {
            return Err(Error::IncorrectPacketFormat);
        }

        let variable_header_index = fixed_header.header_len;
        bytes.advance(variable_header_index);
        let topic = read_mqtt_bytes(&mut bytes)?;
        validate_publish_topic_name(&topic)?;

        // Packet identifier exists where QoS > 0
        let pkid = match qos {
            QoS::AtMostOnce => 0,
            QoS::AtLeastOnce | QoS::ExactlyOnce => read_u16(&mut bytes)?,
        };

        if qos != QoS::AtMostOnce && pkid == 0 {
            return Err(Error::PacketIdZero);
        }

        let publish = Self {
            dup,
            retain,
            qos,
            pkid,
            delivery_id: None,
            topic,
            payload: bytes,
        };

        Ok(publish)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        transactional_write(buffer, |buffer| self.write_inner::<true>(buffer))
    }

    #[cfg(feature = "bench-instrumentation")]
    #[doc(hidden)]
    pub fn write_prevalidated(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        transactional_write(buffer, |buffer| self.write_inner::<false>(buffer))
    }

    fn write_inner<const VALIDATE_TOPIC: bool>(
        &self,
        buffer: &mut BytesMut,
    ) -> Result<usize, Error> {
        if self.qos == QoS::AtMostOnce && self.dup {
            return Err(Error::IncorrectPacketFormat);
        }

        let len = self.len();

        let dup = u8::from(self.dup);
        let qos = self.qos as u8;
        let retain = u8::from(self.retain);
        buffer.put_u8(0b0011_0000 | retain | (qos << 1) | (dup << 3));

        if VALIDATE_TOPIC {
            validate_publish_topic_name(&self.topic)?;
        }

        let count = write_remaining_length(buffer, len)?;
        write_mqtt_bytes(buffer, &self.topic)?;

        if self.qos != QoS::AtMostOnce {
            let pkid = self.pkid;
            if pkid == 0 {
                return Err(Error::PacketIdZero);
            }

            buffer.put_u16(pkid);
        }

        buffer.extend_from_slice(&self.payload);

        Ok(1 + count + len)
    }
}

fn validate_publish_topic_name(topic: &[u8]) -> Result<(), Error> {
    if topic.is_empty() {
        return Err(Error::IncorrectPacketFormat);
    }

    if topic.iter().any(|&b| b == b'+' || b == b'#') {
        return Err(Error::IncorrectPacketFormat);
    }

    let topic = core::str::from_utf8(topic).map_err(|source| Error::TopicNotUtf8 { source })?;
    if topic.contains('\0') {
        return Err(Error::MalformedPacket);
    }

    Ok(())
}

impl fmt::Debug for Publish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let topic = core::str::from_utf8(&self.topic).unwrap_or("<invalid utf-8>");
        write!(
            f,
            "Topic = {}, Qos = {:?}, Retain = {}, Pkid = {:?}, Payload Size = {}",
            topic,
            self.qos,
            self.retain,
            self.pkid,
            self.payload.len()
        )
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parse_fixed_header;
    use alloc::vec;
    use bytes::{Bytes, BytesMut};
    use pretty_assertions::assert_eq;

    #[test]
    fn delivery_identity_is_local_to_the_receiver() {
        let mut packet = Publish::new("a", QoS::AtLeastOnce, vec![42]);
        packet.pkid = 7;
        let mut original = BytesMut::new();
        packet.write(&mut original).unwrap();
        let mut delivered = packet.clone();
        delivered.delivery_id = core::num::NonZeroU64::new(42);
        assert_eq!(delivered, packet);
        assert_eq!(delivered.size(), packet.size());
        let mut wire = BytesMut::new();
        delivered.write(&mut wire).unwrap();
        assert_eq!(wire, original);
        let header = crate::parse_fixed_header(wire.iter()).unwrap();
        let decoded = Publish::read(header, wire.freeze()).unwrap();
        assert_eq!(decoded.delivery_id, None);
    }

    #[test]
    fn qos1_publish_parsing_works() {
        let stream = &[
            0b0011_0010,
            11, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // variable header. topic name = 'a/b'
            0x00,
            0x0a, // variable header. pkid = 10
            0xF1,
            0xF2,
            0xF3,
            0xF4, // publish payload
            0xDE,
            0xAD,
            0xBE,
            0xEF, // extra packets in the stream
        ];

        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes).unwrap();

        let payload = &[0xF1, 0xF2, 0xF3, 0xF4];
        assert_eq!(
            packet,
            Publish {
                dup: false,
                qos: QoS::AtLeastOnce,
                retain: false,
                topic: Bytes::from_static(b"a/b"),
                pkid: 10,
                delivery_id: None,
                payload: Bytes::from(&payload[..]),
            }
        );
    }

    #[test]
    fn qos0_publish_parsing_works() {
        let stream = &[
            0b0011_0000,
            7, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // variable header. topic name = 'a/b'
            0x01,
            0x02, // payload
            0xDE,
            0xAD,
            0xBE,
            0xEF, // extra packets in the stream
        ];

        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes).unwrap();

        assert_eq!(
            packet,
            Publish {
                dup: false,
                qos: QoS::AtMostOnce,
                retain: false,
                topic: Bytes::from_static(b"a/b"),
                pkid: 0,
                delivery_id: None,
                payload: Bytes::from(&[0x01, 0x02][..]),
            }
        );
    }

    #[test]
    fn publish_parsing_preserves_retain_flag() {
        let stream = &[
            0b0011_0001,
            7, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // variable header. topic name = 'a/b'
            0x01,
            0x02, // payload
        ];

        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes).unwrap();

        assert_eq!(
            packet,
            Publish {
                dup: false,
                qos: QoS::AtMostOnce,
                retain: true,
                topic: Bytes::from_static(b"a/b"),
                pkid: 0,
                delivery_id: None,
                payload: Bytes::from(&[0x01, 0x02][..]),
            }
        );
    }

    #[test]
    fn publish_parsing_accepts_retained_empty_payload() {
        let stream = &[
            0b0011_0001,
            5, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // variable header. topic name = 'a/b'
        ];

        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes).unwrap();

        assert_eq!(
            packet,
            Publish {
                dup: false,
                qos: QoS::AtMostOnce,
                retain: true,
                topic: Bytes::from_static(b"a/b"),
                pkid: 0,
                delivery_id: None,
                payload: Bytes::new(),
            }
        );
    }

    #[test]
    fn qos1_publish_encoding_works() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtLeastOnce,
            retain: false,
            topic: Bytes::from_static(b"a/b"),
            pkid: 10,
            delivery_id: None,
            payload: Bytes::from(vec![0xF1, 0xF2, 0xF3, 0xF4]),
        };

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        assert_eq!(
            buf,
            vec![
                0b0011_0010,
                11,
                0x00,
                0x03,
                b'a',
                b'/',
                b'b',
                0x00,
                0x0a,
                0xF1,
                0xF2,
                0xF3,
                0xF4
            ]
        );
    }

    #[test]
    fn qos0_publish_encoding_works() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(b"a/b"),
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1, 0xE2, 0xE3, 0xE4]),
        };

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        assert_eq!(
            buf,
            vec![
                0b0011_0000,
                9,
                0x00,
                0x03,
                b'a',
                b'/',
                b'b',
                0xE1,
                0xE2,
                0xE3,
                0xE4
            ]
        );
    }

    #[test]
    fn publish_encoding_accepts_retained_empty_payload() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: true,
            topic: Bytes::from_static(b"a/b"),
            pkid: 0,
            delivery_id: None,
            payload: Bytes::new(),
        };

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        assert_eq!(buf, vec![0b0011_0001, 5, 0x00, 0x03, b'a', b'/', b'b']);
    }

    #[test]
    fn qos0_publish_encoding_omits_packet_identifier_even_if_struct_has_pkid() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(b"a/b"),
            pkid: 10,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1, 0xE2]),
        };

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        assert_eq!(
            buf,
            vec![0b0011_0000, 7, 0x00, 0x03, b'a', b'/', b'b', 0xE1, 0xE2]
        );
    }

    #[test]
    fn publish_parsing_rejects_empty_topic() {
        let stream = &[0b0011_0000, 2, 0x00, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn publish_parsing_rejects_wildcards_in_topic_name() {
        let stream = &[0b0011_0000, 5, 0x00, 0x03, b'a', b'/', b'#'];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn publish_encoding_rejects_empty_topic() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(b""),
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1, 0xE2]),
        };

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn publish_parsing_rejects_dup_set_for_qos0() {
        let stream = &[
            0b0011_1000,
            7, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // variable header. topic name = 'a/b'
            0x01,
            0x02, // payload
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn publish_parsing_rejects_qos_bits_11() {
        let stream = &[
            0b0011_0110,
            9, // packet type, flags and remaining len
            0x00,
            0x03,
            b'a',
            b'/',
            b'b', // topic name = 'a/b'
            0x00,
            0x0a, // packet identifier
            0x01,
            0x02, // payload
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::InvalidQoS(3))));
    }

    #[test]
    fn publish_encoding_rejects_dup_set_for_qos0() {
        let publish = Publish {
            dup: true,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(b"a/b"),
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1, 0xE2]),
        };

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    /// MQTT-1.5.3-1: Publish topic name MUST be well-formed
    /// UTF-8 and MUST NOT include surrogate code points (U+D800..U+DFFF).
    #[test]
    fn publish_parsing_rejects_surrogate_in_topic_name() {
        // QoS 0 PUBLISH with topic containing U+D800 (CESU-8: 0xED 0xA0 0x80)
        let stream = &[
            0b0011_0000,
            5, // packet type, flags and remaining len
            0x00,
            0x03, // topic length = 3
            0xED,
            0xA0,
            0x80, // topic = U+D800 (surrogate)
            0x01,
            0x02, // payload
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn publish_encoding_rejects_surrogate_in_topic_name() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(&[0xED, 0xA0, 0x80]), // U+D800
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1, 0xE2]),
        };

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);
        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn publish_parsing_rejects_overlong_utf8_in_topic_name() {
        // QoS 0 PUBLISH with topic containing overlong encoding of NUL (0xC0 0x80)
        let stream = &[
            0b0011_0000,
            4, // packet type, flags and remaining len
            0x00,
            0x02, // topic length = 2
            0xC0,
            0x80, // topic = overlong U+0000
            0x01, // payload
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);
        assert!(matches!(packet, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn publish_encoding_rejects_overlong_utf8_in_topic_name() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(&[0xC0, 0x80]), // overlong U+0000
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1]),
        };

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);
        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn publish_parsing_rejects_null_character_in_topic_name() {
        let stream = &[
            0b0011_0000,
            5, // packet type, flags and remaining len
            0x00,
            0x03, // topic length = 3
            b'a',
            0x00,
            b'b',
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let publish_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Publish::read(fixed_header, publish_bytes);

        assert!(matches!(packet, Err(Error::MalformedPacket)));
    }

    #[test]
    fn publish_encoding_rejects_null_character_in_topic_name() {
        let publish = Publish {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: Bytes::from_static(b"a\0b"),
            pkid: 0,
            delivery_id: None,
            payload: Bytes::from(vec![0xE1]),
        };

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn maximum_length_publish_topic_round_trips() {
        let topic = "a".repeat(usize::from(u16::MAX));
        let publish = Publish::new(topic.clone(), QoS::AtMostOnce, b"hello".to_vec());
        let mut buffer = BytesMut::new();

        publish.write(&mut buffer).unwrap();

        let fixed_header = parse_fixed_header(buffer.iter()).unwrap();
        let publish_bytes = buffer.split_to(fixed_header.frame_length()).freeze();
        let decoded = Publish::read(fixed_header, publish_bytes).unwrap();
        assert_eq!(decoded.topic.as_ref(), topic.as_bytes());
        assert_eq!(decoded.payload.as_ref(), b"hello");
    }

    #[test]
    fn oversized_publish_topic_preserves_output_buffer() {
        let publish = Publish::new(
            "a".repeat(usize::from(u16::MAX) + 1),
            QoS::AtMostOnce,
            b"hello".to_vec(),
        );
        let mut buffer = BytesMut::from(&b"existing packet"[..]);
        let original = buffer.clone();

        let result = publish.write(&mut buffer);

        assert!(matches!(result, Err(Error::PayloadTooLong)));
        assert_eq!(buffer, original);
    }

    #[test]
    fn publish_topic_with_bom_round_trips_without_stripping() {
        let topic = "\u{FEFF}a/b";
        let publish = Publish::new(topic, QoS::AtMostOnce, vec![0x01, 0x02]);

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        let fixed_header = parse_fixed_header(buf.iter()).unwrap();
        let publish_bytes = buf.split_to(fixed_header.frame_length()).freeze();
        let decoded = Publish::read(fixed_header, publish_bytes).unwrap();

        assert_eq!(core::str::from_utf8(&decoded.topic).unwrap(), topic);
    }
}
