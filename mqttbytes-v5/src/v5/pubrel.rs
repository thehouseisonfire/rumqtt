use super::{Error, FixedHeader, len_len};
use alloc::{string::String, vec::Vec};
use bytes::{Bytes, BytesMut};

/// Return code in `PubRel`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PubRelReason {
    Success = 0,
    PacketIdentifierNotFound = 146,
}

/// `QoS2` Publish release, in response to PUBREC packet
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubRel {
    pub pkid: u16,
    pub reason: PubRelReason,
    pub properties: Option<PubRelProperties>,
}

impl PubRel {
    #[must_use]
    pub const fn new(pkid: u16, properties: Option<PubRelProperties>) -> Self {
        Self {
            pkid,
            reason: PubRelReason::Success,
            properties,
        }
    }

    #[must_use]
    pub fn size(&self) -> usize {
        // If there are no properties during success, sending reason code is optional
        if self.reason == PubRelReason::Success && self.properties.is_none() {
            return 4;
        }

        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    fn len(&self) -> usize {
        let mut len = 2 + 1; // pkid + reason

        // The Reason Code and Property Length can be omitted if the Reason Code is 0x00 (Success)
        // and there are no Properties. In this case the PUBREL has a Remaining Length of 2.
        // <https://docs.oasis-open.org/mqtt/mqtt/v5.0/os/mqtt-v5.0-os.html#_Toc3901144>
        if self.reason == PubRelReason::Success && self.properties.is_none() {
            return 2;
        }

        if let Some(p) = &self.properties {
            let properties_len = p.len();
            let properties_len_len = len_len(properties_len);
            len += properties_len_len + properties_len;
        } else {
            len += 1;
        }

        len
    }

    #[inline]
    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        let body = super::ack_body(fixed_header, bytes, 0x62)?;
        let mut cursor = mqttbytes_core::ReadCursor::new(&body);
        if body.len() == 2 {
            return Ok(Self::new(crate::borrowed::packet_id(&mut cursor)?, None));
        }
        let (pkid, reason, properties) = super::read_extended_ack(fixed_header, &mut cursor)?;
        Ok(Self {
            pkid,
            reason: super::pubrel_reason(reason)?,
            properties: properties.map(Into::into),
        })
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubRelProperties {
    pub reason_string: Option<String>,
    pub user_properties: Vec<(String, String)>,
}

impl PubRelProperties {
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
        super::encode::pubrel_properties(self, buffer)
    }
}

impl TryFrom<u8> for PubRelReason {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Success),
            146 => Ok(Self::PacketIdentifierNotFound),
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
        let pubrel_props = PubRelProperties {
            reason_string: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let pubrel_pkt = PubRel::new(1, Some(pubrel_props));

        let size_from_size = pubrel_pkt.size();
        let size_from_write = pubrel_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn reason_code_cast_matches_spec() {
        assert_eq!(PubRelReason::Success as u8, 0);
        assert_eq!(PubRelReason::PacketIdentifierNotFound as u8, 146);
    }

    #[test]
    fn reason_and_code_round_trip() {
        let values = [
            (0, PubRelReason::Success),
            (146, PubRelReason::PacketIdentifierNotFound),
        ];

        for (raw, parsed) in values {
            assert_eq!(super::super::pubrel_reason(raw).unwrap(), parsed);
            assert_eq!(parsed as u8, raw);
        }
    }

    #[test]
    fn reason_invalid_code_errors() {
        assert!(matches!(
            super::super::pubrel_reason(42),
            Err(Error::InvalidConnectReturnCode(42))
        ));
    }

    #[test]
    fn pubrel_parsing_rejects_zero_packet_identifier() {
        let packet = Bytes::from_static(&[
            0x62, 0x02, // packet type + remaining length
            0x00, 0x00, // pkid = 0
        ]);

        let fixed_header = FixedHeader::new(0x62, 1, 0x02);
        assert!(matches!(
            PubRel::read(fixed_header, packet),
            Err(Error::PacketIdZero)
        ));
    }

    #[test]
    fn pubrel_encoding_rejects_zero_packet_identifier() {
        let ack = PubRel::new(0, None);
        let mut buffer = BytesMut::new();

        assert!(matches!(ack.write(&mut buffer), Err(Error::PacketIdZero)));
    }
}
