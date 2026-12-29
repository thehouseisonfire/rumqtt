use super::{BytesMut, Error, FixedHeader, len_len};
use alloc::{string::String, vec, vec::Vec};
use bytes::Bytes;

/// Unsubscribe packet
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Unsubscribe {
    pub pkid: u16,
    pub filters: Vec<String>,
    pub properties: Option<UnsubscribeProperties>,
}

impl Unsubscribe {
    pub fn new<S: Into<String>>(filter: S, properties: Option<UnsubscribeProperties>) -> Self {
        Self {
            filters: vec![filter.into()],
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
        // Packet id + length of filters (unlike subscribe, this just a string.
        // Hence 2 is prefixed for len per filter)
        let mut len = 2 + self.filters.iter().fold(0, |s, t| 2 + s + t.len());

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
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::Unsubscribe)? {
            super::Packet::Unsubscribe(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeProperties {
    pub user_properties: Vec<(String, String)>,
}

impl UnsubscribeProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        for (key, value) in &self.user_properties {
            len += 1 + 2 + key.len() + 2 + value.len();
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        super::read_properties(bytes, crate::borrowed::Location::Unsubscribe)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::unsubscribe_properties(self, buffer)
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use crate::v5::Packet;
    use alloc::{vec, vec::Vec};
    use bytes::BytesMut;
    use pretty_assertions::assert_eq;

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let unsubscribe_props = UnsubscribeProperties {
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let unsubscribe_pkt = Unsubscribe::new("hello/world", Some(unsubscribe_props));
        let unsubscribe_pkt = Unsubscribe {
            pkid: 1,
            ..unsubscribe_pkt
        };

        let size_from_size = unsubscribe_pkt.size();
        let size_from_write = unsubscribe_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn unsubscribe_parsing_rejects_zero_packet_identifier() {
        let mut bytes = BytesMut::from(
            &[
                0xA2, // UNSUBSCRIBE
                0x06, // remaining length
                0x00, 0x00, // packet identifier
                0x00, // properties length
                0x00, 0x01, b'a', // topic filter
            ][..],
        );

        let result = Packet::read(&mut bytes, Some(1024));

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn unsubscribe_encoding_rejects_zero_packet_identifier() {
        let unsubscribe = Unsubscribe::new("a", None);
        let mut bytes = BytesMut::new();

        let result = unsubscribe.write(&mut bytes);

        assert!(matches!(result, Err(Error::PacketIdZero)));
        assert!(bytes.is_empty());
    }

    #[test]
    fn unsubscribe_parsing_rejects_empty_payload() {
        let mut bytes = BytesMut::from(
            &[
                0xA2, // UNSUBSCRIBE
                0x03, // remaining length
                0x00, 0x01, // packet identifier
                0x00, // properties length
            ][..],
        );

        let result = Packet::read(&mut bytes, Some(1024));

        assert!(matches!(result, Err(Error::EmptyUnsubscription)));
    }

    #[test]
    fn unsubscribe_encoding_rejects_empty_payload() {
        let unsubscribe = Unsubscribe {
            pkid: 1,
            filters: Vec::new(),
            properties: None,
        };
        let mut bytes = BytesMut::from(&b"prefix"[..]);

        let result = unsubscribe.write(&mut bytes);

        assert!(matches!(result, Err(Error::EmptyUnsubscription)));
        assert_eq!(&bytes[..], b"prefix");
    }
}
