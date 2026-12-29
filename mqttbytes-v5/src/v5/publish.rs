use super::{
    BufMut, BytesMut, DisconnectReasonCode, Error, FixedHeader, PropertyType, QoS, len_len, length,
    property, qos, read_mqtt_bytes, read_mqtt_string, read_u8, read_u16, read_u32,
    transactional_write, validate_mqtt_string, write_mqtt_bytes, write_mqtt_string,
    write_remaining_length,
};
use alloc::{string::String, vec::Vec};
use bytes::{Buf, Bytes};

/// Publish packet
#[derive(Clone, Debug, Eq, Default)]
pub struct Publish {
    pub dup: bool,
    pub qos: QoS,
    pub retain: bool,
    pub topic: Bytes,
    pub pkid: u16,
    pub payload: Bytes,
    pub properties: Option<PublishProperties>,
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
            && self.properties == other.properties
    }
}

impl Publish {
    pub fn new<T: Into<String>, P: Into<Bytes>>(
        topic: T,
        qos: QoS,
        payload: P,
        properties: Option<PublishProperties>,
    ) -> Self {
        let topic = Bytes::from(topic.into().into_bytes());
        Self {
            qos,
            topic,
            payload: payload.into(),
            properties,
            ..Default::default()
        }
    }

    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    fn len(&self) -> usize {
        let mut len = 2 + self.topic.len();
        if self.qos != QoS::AtMostOnce && self.pkid != 0 {
            len += 2;
        }

        if let Some(p) = &self.properties {
            let properties_len = p.len();
            let properties_len_len = len_len(properties_len);
            len += properties_len_len + properties_len;
        } else {
            // just 1 byte representing 0 len
            len += 1;
        }

        len += self.payload.len();
        len
    }

    pub fn read(fixed_header: FixedHeader, mut bytes: Bytes) -> Result<Self, Error> {
        let qos_num = (fixed_header.byte1 & 0b0110) >> 1;
        let qos = qos(qos_num).map_err(|_| Error::MalformedPacket)?;
        let dup = (fixed_header.byte1 & 0b1000) != 0;
        let retain = (fixed_header.byte1 & 0b0001) != 0;
        if qos == QoS::AtMostOnce && dup {
            return Err(Error::MalformedPacket);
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

        let properties = PublishProperties::read(&mut bytes)?;
        let publish = Self {
            dup,
            retain,
            qos,
            pkid,
            delivery_id: None,
            topic,
            payload: bytes,
            properties,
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
            return Err(Error::MalformedPacket);
        }

        let len = self.len();

        let dup = u8::from(self.dup);
        let qos = self.qos as u8;
        let retain = u8::from(self.retain);
        buffer.put_u8(0b0011_0000 | retain | (qos << 1) | (dup << 3));

        let count = write_remaining_length(buffer, len)?;
        if VALIDATE_TOPIC {
            validate_publish_topic_name(&self.topic)?;
        }
        write_mqtt_bytes(buffer, &self.topic)?;

        if self.qos != QoS::AtMostOnce {
            let pkid = self.pkid;
            if pkid == 0 {
                return Err(Error::PacketIdZero);
            }

            buffer.put_u16(pkid);
        }

        if let Some(p) = &self.properties {
            p.write(buffer)?;
        } else {
            write_remaining_length(buffer, 0)?;
        }

        buffer.extend_from_slice(&self.payload);

        Ok(1 + count + len)
    }
}

fn validate_publish_topic_name(topic: &[u8]) -> Result<(), Error> {
    let topic = validate_mqtt_string(topic)?;
    if topic.contains('+') || topic.contains('#') {
        return Err(Error::MalformedPacket);
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublishProperties {
    pub payload_format_indicator: Option<u8>,
    pub message_expiry_interval: Option<u32>,
    pub topic_alias: Option<u16>,
    pub response_topic: Option<String>,
    pub correlation_data: Option<Bytes>,
    pub user_properties: Vec<(String, String)>,
    pub subscription_identifiers: Vec<usize>,
    pub content_type: Option<String>,
}

impl PublishProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        if self.payload_format_indicator.is_some() {
            len += 1 + 1;
        }

        if self.message_expiry_interval.is_some() {
            len += 1 + 4;
        }

        if self.topic_alias.is_some() {
            len += 1 + 2;
        }

        if let Some(topic) = &self.response_topic {
            len += 1 + 2 + topic.len();
        }

        if let Some(data) = &self.correlation_data {
            len += 1 + 2 + data.len();
        }

        for (key, value) in &self.user_properties {
            len += 1 + 2 + key.len() + 2 + value.len();
        }

        for id in &self.subscription_identifiers {
            len += 1 + len_len(*id);
        }

        if let Some(typ) = &self.content_type {
            len += 1 + 2 + typ.len();
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        let mut payload_format_indicator = None;
        let mut message_expiry_interval = None;
        let mut topic_alias = None;
        let mut response_topic = None;
        let mut correlation_data = None;
        let mut user_properties = Vec::new();
        let mut subscription_identifiers = Vec::new();
        let mut content_type = None;

        let (properties_len_len, properties_len) = length(bytes.iter())?;
        bytes.advance(properties_len_len);
        if properties_len == 0 {
            return Ok(None);
        }

        let mut cursor = 0;
        // read until cursor reaches property length. properties_len = 0 will skip this loop
        while cursor < properties_len {
            let prop = read_u8(bytes)?;
            cursor += 1;

            match property(prop)? {
                PropertyType::PayloadFormatIndicator => {
                    payload_format_indicator = Some(read_u8(bytes)?);
                    cursor += 1;
                }
                PropertyType::MessageExpiryInterval => {
                    message_expiry_interval = Some(read_u32(bytes)?);
                    cursor += 4;
                }
                PropertyType::TopicAlias => {
                    let alias = read_u16(bytes)?;
                    if alias == 0 {
                        return Err(Error::ProtocolViolation(
                            DisconnectReasonCode::TopicAliasInvalid,
                        ));
                    }
                    topic_alias = Some(alias);
                    cursor += 2;
                }
                PropertyType::ResponseTopic => {
                    let topic = read_mqtt_string(bytes)?;
                    cursor += 2 + topic.len();
                    response_topic = Some(topic);
                }
                PropertyType::CorrelationData => {
                    let data = read_mqtt_bytes(bytes)?;
                    cursor += 2 + data.len();
                    correlation_data = Some(data);
                }
                PropertyType::UserProperty => {
                    let key = read_mqtt_string(bytes)?;
                    let value = read_mqtt_string(bytes)?;
                    cursor += 2 + key.len() + 2 + value.len();
                    user_properties.push((key, value));
                }
                PropertyType::SubscriptionIdentifier => {
                    let (id_len, id) = length(bytes.iter())?;
                    cursor += 1 + id_len;
                    bytes.advance(id_len);
                    subscription_identifiers.push(id);
                }
                PropertyType::ContentType => {
                    let typ = read_mqtt_string(bytes)?;
                    cursor += 2 + typ.len();
                    content_type = Some(typ);
                }
                _ => return Err(Error::InvalidPropertyType(prop)),
            }
        }

        Ok(Some(Self {
            payload_format_indicator,
            message_expiry_interval,
            topic_alias,
            response_topic,
            correlation_data,
            user_properties,
            subscription_identifiers,
            content_type,
        }))
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        transactional_write(buffer, |buffer| self.write_inner(buffer))
    }

    fn write_inner(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        let len = self.len();
        write_remaining_length(buffer, len)?;

        if let Some(payload_format_indicator) = self.payload_format_indicator {
            buffer.put_u8(PropertyType::PayloadFormatIndicator as u8);
            buffer.put_u8(payload_format_indicator);
        }

        if let Some(message_expiry_interval) = self.message_expiry_interval {
            buffer.put_u8(PropertyType::MessageExpiryInterval as u8);
            buffer.put_u32(message_expiry_interval);
        }

        if let Some(topic_alias) = self.topic_alias {
            if topic_alias == 0 {
                return Err(Error::ProtocolViolation(
                    DisconnectReasonCode::TopicAliasInvalid,
                ));
            }
            buffer.put_u8(PropertyType::TopicAlias as u8);
            buffer.put_u16(topic_alias);
        }

        if let Some(topic) = &self.response_topic {
            buffer.put_u8(PropertyType::ResponseTopic as u8);
            write_mqtt_string(buffer, topic)?;
        }

        if let Some(data) = &self.correlation_data {
            buffer.put_u8(PropertyType::CorrelationData as u8);
            write_mqtt_bytes(buffer, data)?;
        }

        for (key, value) in &self.user_properties {
            buffer.put_u8(PropertyType::UserProperty as u8);
            write_mqtt_string(buffer, key)?;
            write_mqtt_string(buffer, value)?;
        }

        for id in &self.subscription_identifiers {
            buffer.put_u8(PropertyType::SubscriptionIdentifier as u8);
            write_remaining_length(buffer, *id)?;
        }

        if let Some(typ) = &self.content_type {
            buffer.put_u8(PropertyType::ContentType as u8);
            write_mqtt_string(buffer, typ)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use crate::v5::Packet;
    use alloc::vec;
    use bytes::{Bytes, BytesMut};
    use pretty_assertions::assert_eq;

    #[test]
    fn delivery_identity_is_local_to_the_receiver() {
        let mut packet = Publish::new("a", QoS::AtLeastOnce, vec![42], None);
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
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let publish_props = PublishProperties {
            payload_format_indicator: None,
            message_expiry_interval: None,
            topic_alias: None,
            response_topic: None,
            correlation_data: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
            subscription_identifiers: vec![1],
            content_type: None,
        };

        let publish_pkt = Publish::new(
            "hello/world",
            QoS::AtMostOnce,
            vec![1; 10],
            Some(publish_props),
        );

        let size_from_size = publish_pkt.size();
        let size_from_write = publish_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn qos0_publish_encoding_omits_packet_identifier_even_if_struct_has_pkid() {
        let mut publish = Publish::new("a/b", QoS::AtMostOnce, vec![0xE1, 0xE2], None);
        publish.pkid = 10;

        let mut buf = BytesMut::new();
        publish.write(&mut buf).unwrap();

        assert_eq!(
            buf,
            vec![
                0b0011_0000,
                8,
                0x00,
                0x03,
                b'a',
                b'/',
                b'b',
                0x00,
                0xE1,
                0xE2
            ]
        );
    }

    #[test]
    fn qos1_publish_parsing_rejects_zero_packet_identifier() {
        let mut frame = BytesMut::from(
            &[
                0x32, // PUBLISH, QoS=1
                0x0A, // remaining length
                0x00, 0x03, b'a', b'/', b'b', // topic
                0x00, 0x00, // packet identifier
                0x00, // properties length
                0x01, 0x02, // payload
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn qos2_publish_parsing_rejects_zero_packet_identifier() {
        let mut frame = BytesMut::from(
            &[
                0x34, // PUBLISH, QoS=2
                0x0A, // remaining length
                0x00, 0x03, b'a', b'/', b'b', // topic
                0x00, 0x00, // packet identifier
                0x00, // properties length
                0x01, 0x02, // payload
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn qos1_publish_encoding_rejects_zero_packet_identifier() {
        let publish = Publish::new("a/b", QoS::AtLeastOnce, vec![0xE1, 0xE2], None);
        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn qos2_publish_encoding_rejects_zero_packet_identifier() {
        let publish = Publish::new("a/b", QoS::ExactlyOnce, vec![0xE1, 0xE2], None);
        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn invalid_qos_bits_are_reported_as_malformed_packet() {
        let mut frame = BytesMut::from(&[0x36, 0x02, 0x00, 0x00][..]);
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn publish_parsing_rejects_dup_set_for_qos0() {
        let mut frame = BytesMut::from(
            &[
                0x38, // PUBLISH, DUP=1, QoS=0
                0x08, // remaining length
                0x00, 0x03, b'a', b'/', b'b', // topic
                0x00, // properties length
                0x01, 0x02, // payload
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn publish_encoding_rejects_dup_set_for_qos0() {
        let mut publish = Publish::new("a/b", QoS::AtMostOnce, vec![0xE1, 0xE2], None);
        publish.dup = true;

        let mut buf = BytesMut::new();
        let result = publish.write(&mut buf);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn read_rejects_topic_with_invalid_utf8() {
        let mut frame = BytesMut::from(
            &[
                0x30, 0x04, // PUBLISH, remaining length
                0x00, 0x01, // topic length
                0xff, // invalid UTF-8
                0x00, // properties length
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn read_rejects_topic_with_null_character() {
        let mut frame = BytesMut::from(
            &[
                0x30, 0x06, // PUBLISH, remaining length
                0x00, 0x03, // topic length
                b'a', 0x00, b'b', // topic
                0x00, // properties length
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn write_rejects_topic_with_null_character() {
        let publish = Publish {
            topic: Bytes::from_static(b"a\0b"),
            ..Default::default()
        };
        let mut buffer = BytesMut::new();
        let result = publish.write(&mut buffer);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn maximum_length_publish_topic_round_trips() {
        let topic = "a".repeat(usize::from(u16::MAX));
        let publish = Publish::new(
            topic.clone(),
            QoS::AtMostOnce,
            Bytes::from_static(b"hello"),
            None,
        );
        let mut buffer = BytesMut::new();

        publish.write(&mut buffer).unwrap();

        let decoded = Packet::read(&mut buffer, Some(100_000)).unwrap();
        let Packet::Publish(decoded) = decoded else {
            panic!("expected PUBLISH packet");
        };
        assert_eq!(decoded.topic.as_ref(), topic.as_bytes());
        assert_eq!(decoded.payload.as_ref(), b"hello");
    }

    #[test]
    fn oversized_publish_topic_preserves_output_buffer() {
        let publish = Publish::new(
            "a".repeat(usize::from(u16::MAX) + 1),
            QoS::AtMostOnce,
            Bytes::from_static(b"hello"),
            None,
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
        let publish = Publish::new(topic, QoS::AtMostOnce, vec![0x01, 0x02], None);

        let mut buffer = BytesMut::new();
        publish.write(&mut buffer).unwrap();

        let mut frame = buffer.clone();
        let decoded = Packet::read(&mut frame, Some(1024)).unwrap();
        let Packet::Publish(decoded) = decoded else {
            panic!("expected PUBLISH packet");
        };

        assert_eq!(core::str::from_utf8(&decoded.topic).unwrap(), topic);
    }

    #[test]
    fn read_rejects_topic_with_wildcard() {
        let mut frame = BytesMut::from(
            &[
                0x30, 0x06, // PUBLISH, remaining length
                0x00, 0x03, // topic length
                b'a', b'/', b'#', // topic
                0x00, // properties length
            ][..],
        );
        let result = Packet::read(&mut frame, Some(1024));

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn write_rejects_topic_with_wildcard() {
        let publish = Publish {
            topic: Bytes::from_static(b"a/+"),
            ..Default::default()
        };
        let mut buffer = BytesMut::new();
        let result = publish.write(&mut buffer);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn read_rejects_topic_alias_zero() {
        let mut bytes = Bytes::from_static(&[
            0x03, // properties length
            0x23, // TopicAlias property
            0x00, 0x00, // value = 0
        ]);
        let result = PublishProperties::read(&mut bytes);

        assert!(matches!(
            result,
            Err(Error::ProtocolViolation(
                DisconnectReasonCode::TopicAliasInvalid
            ))
        ));
    }

    #[test]
    fn write_rejects_topic_alias_zero() {
        let properties = PublishProperties {
            topic_alias: Some(0),
            ..Default::default()
        };
        let mut buffer = BytesMut::from(&b"existing packet"[..]);
        let original = buffer.clone();
        let result = properties.write(&mut buffer);

        assert!(matches!(
            result,
            Err(Error::ProtocolViolation(
                DisconnectReasonCode::TopicAliasInvalid
            ))
        ));
        assert_eq!(buffer, original);
    }
}
