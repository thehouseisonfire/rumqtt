use super::{Error, FixedHeader, len_len};
use alloc::{string::String, vec::Vec};
use bytes::{Bytes, BytesMut};

/// Acknowledgement to unsubscribe
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubAck {
    pub pkid: u16,
    pub reasons: Vec<UnsubAckReason>,
    pub properties: Option<UnsubAckProperties>,
}

impl UnsubAck {
    fn len(&self) -> usize {
        let mut len = 2 + self.reasons.len();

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

    #[must_use]
    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::UnsubAck)? {
            super::Packet::UnsubAck(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UnsubAckReason {
    Success = 0x00,
    NoSubscriptionExisted = 0x11,
    UnspecifiedError = 0x80,
    ImplementationSpecificError = 0x83,
    NotAuthorized = 0x87,
    TopicFilterInvalid = 0x8F,
    PacketIdentifierInUse = 0x91,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubAckProperties {
    pub reason_string: Option<String>,
    pub user_properties: Vec<(String, String)>,
}

impl UnsubAckProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        if let Some(reason) = &self.reason_string {
            len += 1 + 2 + reason.len();
        }

        for (key, value) in &self.user_properties {
            len += 1 + 2 + key.len() + 2 + value.len();
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        super::read_ack_properties(bytes, crate::borrowed::Location::UnsubAck)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::unsuback_properties(self, buffer)
    }
}

pub const fn code(reason: UnsubAckReason) -> u8 {
    reason as u8
}

impl TryFrom<u8> for UnsubAckReason {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Success),
            0x11 => Ok(Self::NoSubscriptionExisted),
            0x80 => Ok(Self::UnspecifiedError),
            0x83 => Ok(Self::ImplementationSpecificError),
            0x87 => Ok(Self::NotAuthorized),
            0x8F => Ok(Self::TopicFilterInvalid),
            0x91 => Ok(Self::PacketIdentifierInUse),
            _ => Err(Error::InvalidSubscribeReasonCode(value)),
        }
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use alloc::{vec, vec::Vec};
    use bytes::{Bytes, BytesMut};
    use pretty_assertions::assert_eq;

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let unsuback_props = UnsubAckProperties {
            reason_string: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let unsuback_pkt = UnsubAck {
            pkid: 1,
            reasons: vec![UnsubAckReason::Success],
            properties: Some(unsuback_props),
        };

        let size_from_size = unsuback_pkt.size();
        let size_from_write = unsuback_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn reason_and_code_round_trip() {
        let values = [
            (0x00, UnsubAckReason::Success),
            (0x11, UnsubAckReason::NoSubscriptionExisted),
            (0x80, UnsubAckReason::UnspecifiedError),
            (0x83, UnsubAckReason::ImplementationSpecificError),
            (0x87, UnsubAckReason::NotAuthorized),
            (0x8F, UnsubAckReason::TopicFilterInvalid),
            (0x91, UnsubAckReason::PacketIdentifierInUse),
        ];

        for (raw, parsed) in values {
            assert_eq!(super::super::unsuback_reason(raw).unwrap(), parsed);
            assert_eq!(code(parsed), raw);
        }
    }

    #[test]
    fn reason_invalid_code_errors() {
        assert!(matches!(
            super::super::unsuback_reason(42),
            Err(Error::InvalidSubscribeReasonCode(42))
        ));
    }

    #[test]
    fn write_multiple_reasons_bytes() {
        let mut buffer = BytesMut::new();
        let unsuback = UnsubAck {
            pkid: 10,
            reasons: vec![
                UnsubAckReason::Success,
                UnsubAckReason::NoSubscriptionExisted,
                UnsubAckReason::PacketIdentifierInUse,
            ],
            properties: None,
        };

        unsuback.write(&mut buffer).unwrap();

        let expected = [
            0xB0, // Packet type
            0x06, // Remaining length
            0x00, 0x0A, // pkid
            0x00, // properties length
            0x00, // Success
            0x11, // NoSubscriptionExisted
            0x91, // PacketIdentifierInUse
        ];
        assert_eq!(&buffer[..], &expected);
    }

    #[test]
    fn read_errors_on_invalid_first_reason_code() {
        let packet = Bytes::from_static(&[
            0xB0, 0x0B, // packet type + remaining length
            0x00, 0x0A, // pkid
            0x00, // properties length
            0xFF, // invalid first reason code
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // trailing reason bytes
        ]);

        let fixed_header = FixedHeader::new(0xB0, 1, 0x0B);
        assert!(matches!(
            UnsubAck::read(fixed_header, packet),
            Err(Error::InvalidSubscribeReasonCode(0xFF))
        ));
    }

    #[test]
    fn unsuback_parsing_rejects_duplicate_reason_string() {
        let packet = Bytes::from_static(&[
            0xB0, 0x15, // packet type + remaining length
            0x00, 0x0A, // pkid
            0x11, // properties length
            0x1F, 0x00, 0x05, b'f', b'i', b'r', b's', b't', // reason string
            0x1F, 0x00, 0x06, b's', b'e', b'c', b'o', b'n', b'd', // reason string
            0x00, // Success
        ]);

        let fixed_header = FixedHeader::new(0xB0, 1, 0x15);
        assert!(matches!(
            UnsubAck::read(fixed_header, packet),
            Err(Error::ProtocolError)
        ));
    }

    #[test]
    fn unsuback_parsing_rejects_zero_packet_identifier() {
        let packet = Bytes::from_static(&[
            0xB0, 0x04, // packet type + remaining length
            0x00, 0x00, // pkid = 0
            0x00, // properties length
            0x00, // Success
        ]);

        let fixed_header = FixedHeader::new(0xB0, 1, 0x04);
        assert!(matches!(
            UnsubAck::read(fixed_header, packet),
            Err(Error::PacketIdZero)
        ));
    }

    #[test]
    fn unsuback_encoding_rejects_zero_packet_identifier() {
        let unsuback = UnsubAck {
            pkid: 0,
            reasons: vec![UnsubAckReason::Success],
            properties: None,
        };
        let mut buffer = BytesMut::from(&b"prefix"[..]);

        let result = unsuback.write(&mut buffer);

        assert!(matches!(result, Err(Error::PacketIdZero)));
        assert_eq!(&buffer[..], b"prefix");
    }

    #[test]
    fn unsuback_encoding_rejects_empty_payload() {
        let unsuback = UnsubAck {
            pkid: 1,
            reasons: Vec::new(),
            properties: None,
        };
        let mut buffer = BytesMut::from(&b"prefix"[..]);

        let result = unsuback.write(&mut buffer);

        assert!(matches!(result, Err(Error::PayloadRequired)));
        assert_eq!(&buffer[..], b"prefix");
    }
}
