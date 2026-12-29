use super::{
    BufMut, BytesMut, Error, FixedHeader, QoS, len_len, qos, read_mqtt_string, read_u8,
    write_mqtt_string,
};
use crate::borrowed::validate_subscribe_filter;
use alloc::{string::String, vec, vec::Vec};
use bytes::{Buf, Bytes};

/// Subscription packet
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Subscribe {
    pub pkid: u16,
    pub filters: Vec<SubscribeFilter>,
    pub properties: Option<SubscribeProperties>,
}

impl Subscribe {
    #[must_use]
    pub fn new(filter: SubscribeFilter, properties: Option<SubscribeProperties>) -> Self {
        Self {
            filters: vec![filter],
            properties,
            ..Default::default()
        }
    }

    pub fn new_many<F>(filters: F, properties: Option<SubscribeProperties>) -> Self
    where
        F: IntoIterator<Item = SubscribeFilter>,
    {
        Self {
            filters: filters.into_iter().collect(),
            properties,
            ..Default::default()
        }
    }

    #[must_use]
    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    fn len(&self) -> usize {
        let mut len = 2 + self.filters.iter().fold(0, |s, t| s + t.len());

        if let Some(p) = &self.properties {
            let properties_len = p.len();
            let properties_len_len = len_len(properties_len);
            len += properties_len_len + properties_len;
        } else {
            // just 1 byte representing 0 len
            len += 1;
        }

        len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::Subscribe)? {
            super::Packet::Subscribe(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

///  Subscription filter
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SubscribeFilter {
    pub path: String,
    pub qos: QoS,
    pub nolocal: bool,
    pub preserve_retain: bool,
    pub retain_forward_rule: RetainForwardRule,
}

impl SubscribeFilter {
    pub fn new<T: Into<String>>(topic: T, qos: QoS) -> Self {
        Self {
            path: topic.into(),
            qos,
            ..Default::default()
        }
    }

    const fn len(&self) -> usize {
        // filter len + filter + options
        2 + self.path.len() + 1
    }

    pub fn read(bytes: &mut Bytes) -> Result<Vec<Self>, Error> {
        // variable header size = 2 (packet identifier)
        let mut filters = Vec::new();

        while bytes.has_remaining() {
            let path = read_mqtt_string(bytes)?;
            let options = read_u8(bytes)?;
            if options & 0b1100_0000 != 0 {
                return Err(Error::IncorrectPacketFormat);
            }
            let requested_qos = options & 0b0000_0011;

            let nolocal = (options >> 2) & 0b0000_0001;
            let nolocal = nolocal != 0;

            let preserve_retain = (options >> 3) & 0b0000_0001;
            let preserve_retain = preserve_retain != 0;

            let retain_forward_rule = (options >> 4) & 0b0000_0011;
            let retain_forward_rule = match retain_forward_rule {
                0 => RetainForwardRule::OnEverySubscribe,
                1 => RetainForwardRule::OnNewSubscribe,
                2 => RetainForwardRule::Never,
                r => return Err(Error::InvalidRetainForwardRule(r)),
            };
            let qos = qos(requested_qos)?;
            validate_subscribe_filter(&path, nolocal)?;

            filters.push(Self {
                path,
                qos,
                nolocal,
                preserve_retain,
                retain_forward_rule,
            });
        }

        Ok(filters)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        validate_subscribe_filter(&self.path, self.nolocal)?;

        let mut options = 0;
        options |= self.qos as u8;

        if self.nolocal {
            options |= 0b0000_0100;
        }

        if self.preserve_retain {
            options |= 0b0000_1000;
        }

        options |= match self.retain_forward_rule {
            RetainForwardRule::OnEverySubscribe => 0b0000_0000,
            RetainForwardRule::OnNewSubscribe => 0b0001_0000,
            RetainForwardRule::Never => 0b0010_0000,
        };

        write_mqtt_string(buffer, self.path.as_str())?;
        buffer.put_u8(options);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RetainForwardRule {
    #[default]
    OnEverySubscribe,
    OnNewSubscribe,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeProperties {
    pub id: Option<usize>,
    pub user_properties: Vec<(String, String)>,
}

impl SubscribeProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        if let Some(id) = &self.id {
            len += 1 + len_len(*id);
        }

        for (key, value) in &self.user_properties {
            len += 1 + 2 + key.len() + 2 + value.len();
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        super::read_properties(bytes, crate::borrowed::Location::Subscribe)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::subscribe_properties(self, buffer)
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use crate::v5::Packet;
    use alloc::{borrow::ToOwned, vec, vec::Vec};
    use bytes::{Bytes, BytesMut};
    use pretty_assertions::assert_eq;

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let subscribe_props = SubscribeProperties {
            id: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let subscribe_pkt = Subscribe::new(
            SubscribeFilter::new("hello/world", QoS::AtMostOnce),
            Some(subscribe_props),
        );
        let subscribe_pkt = Subscribe {
            pkid: 1,
            ..subscribe_pkt
        };

        let size_from_size = subscribe_pkt.size();
        let size_from_write = subscribe_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn subscribe_parsing_rejects_zero_packet_identifier() {
        let mut bytes = BytesMut::from(
            &[
                0x82, // SUBSCRIBE
                0x07, // remaining length
                0x00, 0x00, // packet identifier
                0x00, // properties length
                0x00, 0x01, b'a', // topic filter
                0x00, // subscription options
            ][..],
        );

        let result = Packet::read(&mut bytes, Some(1024));

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn subscribe_encoding_rejects_zero_packet_identifier() {
        let subscribe = Subscribe::new(SubscribeFilter::new("a", QoS::AtMostOnce), None);
        let mut bytes = BytesMut::new();

        let result = subscribe.write(&mut bytes);

        assert!(matches!(result, Err(Error::PacketIdZero)));
        assert!(bytes.is_empty());
    }

    #[test]
    fn subscribe_encoding_rejects_empty_payload() {
        let subscribe = Subscribe {
            pkid: 1,
            filters: Vec::new(),
            properties: None,
        };
        let mut bytes = BytesMut::from(&b"prefix"[..]);

        let result = subscribe.write(&mut bytes);

        assert!(matches!(result, Err(Error::EmptySubscription)));
        assert_eq!(&bytes[..], b"prefix");
    }

    #[test]
    fn subscribe_encoding_rejects_invalid_shared_filters_transactionally() {
        for (path, nolocal) in [
            ("$share//a", false),
            ("$share/group", false),
            ("$share/group/", false),
            ("$share/gr+oup/a", false),
            ("$share/gr#oup/a", false),
            ("$share/group/a/+", true),
        ] {
            let mut filter = SubscribeFilter::new(path, QoS::AtMostOnce);
            filter.nolocal = nolocal;
            let subscribe = Subscribe {
                pkid: 1,
                filters: vec![filter],
                properties: None,
            };
            let mut bytes = BytesMut::from(&b"prefix"[..]);

            let error = subscribe.write(&mut bytes).unwrap_err();
            if nolocal {
                assert!(matches!(error, Error::ProtocolError));
            } else {
                assert!(matches!(error, Error::IncorrectPacketFormat));
            }
            assert_eq!(&bytes[..], b"prefix");
        }
    }

    #[test]
    fn subscribe_parsing_rejects_empty_payload() {
        let mut bytes = BytesMut::from(
            &[
                0x82, // SUBSCRIBE
                0x03, // remaining length
                0x00, 0x01, // packet identifier
                0x00, // properties length
            ][..],
        );

        let result = Packet::read(&mut bytes, Some(1024));

        assert!(matches!(result, Err(Error::EmptySubscription)));
    }

    #[test]
    fn subscribe_parsing_rejects_reserved_subscription_option_bits() {
        for options in [0x40, 0x80] {
            let mut bytes = BytesMut::from(
                &[
                    0x82, // SUBSCRIBE
                    0x07, // remaining length
                    0x00, 0x01, // packet identifier
                    0x00, // properties length
                    0x00, 0x01, b'a',    // topic filter
                    options, // subscription options with a reserved bit set
                ][..],
            );

            let result = Packet::read(&mut bytes, Some(1024));

            assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
        }
    }

    #[test]
    fn subscribe_parsing_rejects_invalid_utf8_filter() {
        let mut bytes = BytesMut::from(
            [
                0x82, // SUBSCRIBE
                0x07, // remaining length
                0x00, 0x01, // packet identifier
                0x00, // properties length
                0x00, 0x01, 0xff, // invalid UTF-8 topic filter
                0x00, // subscription options
            ]
            .as_slice(),
        );

        let result = Packet::read(&mut bytes, Some(1024));

        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn read_rejects_subscription_identifier_zero() {
        let mut bytes = Bytes::from_static(&[0x02, 0x0B, 0x00]);
        let result = SubscribeProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn write_rejects_subscription_identifier_zero() {
        let props = SubscribeProperties {
            id: Some(0),
            user_properties: vec![],
        };

        let mut bytes = BytesMut::new();
        let result = props.write(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn read_subscription_identifier_and_user_property_parses_both() {
        let mut bytes = Bytes::from_static(&[
            0x09, // properties length
            0x0B, // SubscriptionIdentifier property
            0x01, // varint value = 1
            0x26, // UserProperty property
            0x00, 0x01, b'k', // key
            0x00, 0x01, b'v', // value
        ]);

        let properties = SubscribeProperties::read(&mut bytes)
            .unwrap()
            .expect("properties should be present");

        assert_eq!(properties.id, Some(1));
        assert_eq!(
            properties.user_properties,
            vec![("k".to_owned(), "v".to_owned())]
        );
    }

    #[test]
    fn read_user_property_rejects_invalid_utf8_key() {
        let mut bytes = Bytes::from_static(&[
            0x07, // properties length
            0x26, // UserProperty property
            0x00, 0x01, 0xff, // invalid UTF-8 key
            0x00, 0x01, b'v', // value
        ]);

        let result = SubscribeProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn read_user_property_rejects_invalid_utf8_value() {
        let mut bytes = Bytes::from_static(&[
            0x07, // properties length
            0x26, // UserProperty property
            0x00, 0x01, b'k', // key
            0x00, 0x01, 0xff, // invalid UTF-8 value
        ]);

        let result = SubscribeProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::TopicNotUtf8 { .. })));
    }

    #[test]
    fn read_user_property_rejects_null_character_key() {
        let mut bytes = Bytes::from_static(&[
            0x09, // properties length
            0x26, // UserProperty property
            0x00, 0x03, b'a', 0x00, b'b', // key
            0x00, 0x01, b'v', // value
        ]);

        let result = SubscribeProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn read_user_property_rejects_null_character_value() {
        let mut bytes = Bytes::from_static(&[
            0x09, // properties length
            0x26, // UserProperty property
            0x00, 0x01, b'k', // key
            0x00, 0x03, b'a', 0x00, b'b', // value with null
        ]);

        let result = SubscribeProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn write_user_property_rejects_null_character_key_or_value() {
        let mut bytes = BytesMut::new();
        let props = SubscribeProperties {
            id: None,
            user_properties: vec![("a\0b".to_owned(), "v".to_owned())],
        };

        assert!(matches!(
            props.write(&mut bytes),
            Err(Error::MalformedPacket)
        ));

        let mut bytes = BytesMut::new();
        let props = SubscribeProperties {
            id: None,
            user_properties: vec![("k".to_owned(), "a\0b".to_owned())],
        };

        assert!(matches!(
            props.write(&mut bytes),
            Err(Error::MalformedPacket)
        ));
    }
}
