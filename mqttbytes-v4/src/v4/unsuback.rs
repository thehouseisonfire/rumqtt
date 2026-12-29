use bytes::{Bytes, BytesMut};

use crate::{Error, FixedHeader};

/// Acknowledgement to unsubscribe
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubAck {
    pub pkid: u16,
}

impl UnsubAck {
    #[must_use]
    pub const fn new(pkid: u16) -> Self {
        Self { pkid }
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        4
    }

    #[inline]
    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        let body = super::ack_body(fixed_header, bytes, 0xb0)?;
        let pkid = super::read_ack_id(&body)?;
        Ok(Self::new(pkid))
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        super::EncodeRef::packet_ref(self)?.write_owned(payload, usize::MAX)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parse_fixed_header;
    use bytes::BytesMut;

    #[test]
    fn unsuback_parsing_rejects_zero_packet_identifier() {
        let stream = &[0xB0, 0x02, 0x00, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let ack_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = UnsubAck::read(fixed_header, ack_bytes);

        assert!(matches!(packet, Err(Error::PacketIdZero)));
    }

    #[test]
    fn unsuback_encoding_rejects_zero_packet_identifier() {
        let unsuback = UnsubAck::new(0);
        let mut buf = BytesMut::from(&b"prefix"[..]);

        let result = unsuback.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
        assert_eq!(&buf[..], b"prefix");
    }
}
