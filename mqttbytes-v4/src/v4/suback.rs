use super::{Error, FixedHeader, QoS, len_len};
use crate::borrowed::SubscribeReasonCodeRef;
use alloc::vec::Vec;
use bytes::{Bytes, BytesMut};
use core::convert::TryFrom;

/// Acknowledgement to subscribe
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAck {
    pub pkid: u16,
    pub return_codes: Vec<SubscribeReasonCode>,
}

impl SubAck {
    #[must_use]
    pub const fn new(pkid: u16, return_codes: Vec<SubscribeReasonCode>) -> Self {
        Self { pkid, return_codes }
    }

    const fn len(&self) -> usize {
        2 + self.return_codes.len()
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);
        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::SubAck)? {
            super::Packet::SubAck(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        crate::borrowed::write_owned_suback(self.pkid, &self.return_codes, buffer, usize::MAX)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeReasonCode {
    Success(QoS),
    Failure,
}

impl SubscribeReasonCode {
    pub(super) const fn from_ref(reason: SubscribeReasonCodeRef) -> Self {
        match reason {
            SubscribeReasonCodeRef::Success(qos) => Self::Success(qos),
            SubscribeReasonCodeRef::Failure => Self::Failure,
        }
    }
}

impl TryFrom<u8> for SubscribeReasonCode {
    type Error = super::Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(Self::from_ref(crate::borrowed::suback_reason(value)?))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parse_fixed_header;
    use alloc::{vec, vec::Vec};
    use bytes::BytesMut;
    use pretty_assertions::assert_eq;

    #[test]
    fn suback_parsing_works() {
        let stream = vec![
            0x90, 4, // packet type, flags and remaining len
            0x00, 0x0F, // variable header. pkid = 15
            0x01, 0x80, // payload. return codes [success qos1, failure]
            0xDE, 0xAD, 0xBE, 0xEF, // extra packets in the stream
        ];

        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = SubAck::read(fixed_header, ack_bytes).unwrap();

        assert_eq!(
            packet,
            SubAck {
                pkid: 15,
                return_codes: vec![
                    SubscribeReasonCode::Success(QoS::AtLeastOnce),
                    SubscribeReasonCode::Failure,
                ],
            }
        );
    }

    #[test]
    fn suback_parsing_rejects_zero_packet_identifier() {
        let stream = &[
            0x90, 3, // packet type, flags and remaining len
            0x00, 0x00, // variable header. pkid = 0
            0x01, // payload. return code [success qos1]
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = SubAck::read(fixed_header, ack_bytes);

        assert!(matches!(packet, Err(Error::PacketIdZero)));
    }

    #[test]
    fn suback_encoding_rejects_zero_packet_identifier() {
        let suback = SubAck::new(0, vec![SubscribeReasonCode::Success(QoS::AtMostOnce)]);
        let mut buf = BytesMut::from(&b"prefix"[..]);

        let result = suback.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
        assert_eq!(&buf[..], b"prefix");
    }

    #[test]
    fn suback_encoding_rejects_empty_payload() {
        let suback = SubAck::new(1, Vec::new());
        let mut buf = BytesMut::from(&b"prefix"[..]);

        let result = suback.write(&mut buf);

        assert!(matches!(result, Err(Error::PayloadRequired)));
        assert_eq!(&buf[..], b"prefix");
    }

    #[test]
    fn suback_parsing_rejects_invalid_return_code() {
        let stream = &[
            0x90, 3, // packet type, flags and remaining len
            0x00, 0x01, // variable header. pkid = 1
            0x03, // payload. invalid return code
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = SubAck::read(fixed_header, ack_bytes);

        assert!(matches!(packet, Err(Error::InvalidSubscribeReasonCode(3))));
    }
}
