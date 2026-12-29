use super::{Error, FixedHeader, len_len};
use alloc::{string::String, vec::Vec};
use bytes::{Bytes, BytesMut};

/// Return code in puback
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PubAckReason {
    Success = 0,
    NoMatchingSubscribers = 16,
    UnspecifiedError = 128,
    ImplementationSpecificError = 131,
    NotAuthorized = 135,
    TopicNameInvalid = 144,
    PacketIdentifierInUse = 145,
    QuotaExceeded = 151,
    PayloadFormatInvalid = 153,
}

/// Acknowledgement to `QoS1` publish
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubAck {
    pub pkid: u16,
    pub reason: PubAckReason,
    pub properties: Option<PubAckProperties>,
}

impl PubAck {
    #[must_use]
    pub const fn new(pkid: u16, properties: Option<PubAckProperties>) -> Self {
        Self {
            pkid,
            reason: PubAckReason::Success,
            properties,
        }
    }

    #[must_use]
    pub fn size(&self) -> usize {
        if self.reason == PubAckReason::Success && self.properties.is_none() {
            return 4;
        }
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    fn len(&self) -> usize {
        let mut len = 2 + 1; // pkid + reason

        // If there are no properties, sending reason code is optional
        if self.reason == PubAckReason::Success && self.properties.is_none() {
            return 2;
        }

        if let Some(p) = &self.properties {
            let properties_len = p.len();
            let properties_len_len = len_len(properties_len);
            len += properties_len_len + properties_len;
        } else {
            // just 1 byte representing 0 len properties
            len += 1;
        }

        len
    }

    #[inline]
    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        let body = super::ack_body(fixed_header, bytes, 0x40)?;
        let mut cursor = mqttbytes_core::ReadCursor::new(&body);
        if body.len() == 2 {
            return Ok(Self::new(crate::borrowed::packet_id(&mut cursor)?, None));
        }
        let (pkid, reason, properties) = super::read_extended_ack(fixed_header, &mut cursor)?;
        Ok(Self {
            pkid,
            reason: super::puback_reason(reason)?,
            properties: properties.map(Into::into),
        })
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubAckProperties {
    pub reason_string: Option<String>,
    pub user_properties: Vec<(String, String)>,
}

impl PubAckProperties {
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
        super::read_ack_properties(bytes, crate::borrowed::Location::PubAck)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::puback_properties(self, buffer)
    }
}

impl TryFrom<u8> for PubAckReason {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Success),
            16 => Ok(Self::NoMatchingSubscribers),
            128 => Ok(Self::UnspecifiedError),
            131 => Ok(Self::ImplementationSpecificError),
            135 => Ok(Self::NotAuthorized),
            144 => Ok(Self::TopicNameInvalid),
            145 => Ok(Self::PacketIdentifierInUse),
            151 => Ok(Self::QuotaExceeded),
            153 => Ok(Self::PayloadFormatInvalid),
            _ => Err(Error::InvalidConnectReturnCode(value)),
        }
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use alloc::vec;
    use bytes::BytesMut;
    use pretty_assertions::assert_eq;

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let puback_props = PubAckProperties {
            reason_string: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let puback_pkt = PubAck::new(1, Some(puback_props));

        let size_from_size = puback_pkt.size();
        let size_from_write = puback_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn reason_code_cast_matches_spec() {
        assert_eq!(PubAckReason::Success as u8, 0);
        assert_eq!(PubAckReason::NoMatchingSubscribers as u8, 16);
        assert_eq!(PubAckReason::UnspecifiedError as u8, 128);
        assert_eq!(PubAckReason::ImplementationSpecificError as u8, 131);
        assert_eq!(PubAckReason::NotAuthorized as u8, 135);
        assert_eq!(PubAckReason::TopicNameInvalid as u8, 144);
        assert_eq!(PubAckReason::PacketIdentifierInUse as u8, 145);
        assert_eq!(PubAckReason::QuotaExceeded as u8, 151);
        assert_eq!(PubAckReason::PayloadFormatInvalid as u8, 153);
    }

    #[test]
    fn reason_and_code_round_trip() {
        let values = [
            (0, PubAckReason::Success),
            (16, PubAckReason::NoMatchingSubscribers),
            (128, PubAckReason::UnspecifiedError),
            (131, PubAckReason::ImplementationSpecificError),
            (135, PubAckReason::NotAuthorized),
            (144, PubAckReason::TopicNameInvalid),
            (145, PubAckReason::PacketIdentifierInUse),
            (151, PubAckReason::QuotaExceeded),
            (153, PubAckReason::PayloadFormatInvalid),
        ];

        for (raw, parsed) in values {
            assert_eq!(super::super::puback_reason(raw).unwrap(), parsed);
            assert_eq!(parsed as u8, raw);
        }
    }

    #[test]
    fn reason_invalid_code_errors() {
        assert!(matches!(
            super::super::puback_reason(42),
            Err(Error::InvalidConnectReturnCode(42))
        ));
    }

    #[test]
    fn puback_parsing_rejects_zero_packet_identifier() {
        let packet = Bytes::from_static(&[
            0x40, 0x02, // packet type + remaining length
            0x00, 0x00, // pkid = 0
        ]);

        let fixed_header = FixedHeader::new(0x40, 1, 0x02);
        assert!(matches!(
            PubAck::read(fixed_header, packet),
            Err(Error::PacketIdZero)
        ));
    }

    #[test]
    fn puback_encoding_rejects_zero_packet_identifier() {
        let ack = PubAck::new(0, None);
        let mut buffer = BytesMut::new();

        assert!(matches!(ack.write(&mut buffer), Err(Error::PacketIdZero)));
    }
}
