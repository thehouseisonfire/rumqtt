use super::{Error, FixedHeader, len_len};
use bytes::{Bytes, BytesMut};

/// Acknowledgement to `QoS2` publish
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PubRec {
    pub pkid: u16,
}

impl PubRec {
    #[must_use]
    pub const fn new(pkid: u16) -> Self {
        Self { pkid }
    }

    const fn len() -> usize {
        // pkid
        2
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        let len = Self::len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    #[inline]
    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        let body = super::ack_body(fixed_header, bytes, 0x50)?;
        let pkid = super::read_ack_id(&body)?;
        Ok(Self::new(pkid))
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::EncodeRef::packet_ref(self)?.write_owned(buffer, usize::MAX)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parse_fixed_header;
    use bytes::BytesMut;

    #[test]
    fn pubrec_parsing_rejects_invalid_remaining_length() {
        let stream = &[0b0101_0000, 0x03, 0x00, 0x0A, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = PubRec::read(fixed_header, ack_bytes);

        assert!(matches!(packet, Err(Error::PayloadSizeIncorrect)));
    }

    #[test]
    fn pubrec_parsing_rejects_zero_packet_identifier() {
        let stream = &[0b0101_0000, 0x02, 0x00, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = PubRec::read(fixed_header, ack_bytes);

        assert!(matches!(packet, Err(Error::PacketIdZero)));
    }

    #[test]
    fn pubrec_encoding_rejects_zero_packet_identifier() {
        let packet = PubRec { pkid: 0 };
        let mut buf = BytesMut::new();
        let result = packet.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }
}
