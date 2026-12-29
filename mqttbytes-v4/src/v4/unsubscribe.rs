use super::{BytesMut, Error, FixedHeader, len_len};
use alloc::{string::String, vec, vec::Vec};
use bytes::Bytes;

/// Unsubscribe packet
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsubscribe {
    pub pkid: u16,
    pub topics: Vec<String>,
}

impl Unsubscribe {
    pub fn new<S: Into<String>>(topic: S) -> Self {
        Self {
            pkid: 0,
            topics: vec![topic.into()],
        }
    }

    fn len(&self) -> usize {
        // len of pkid + vec![subscribe topics len]
        2 + self.topics.iter().fold(0, |s, t| s + t.len() + 2)
    }

    #[must_use]
    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::Unsubscribe)? {
            super::Packet::Unsubscribe(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        crate::borrowed::write_owned_unsubscribe(self.pkid, &self.topics, payload, usize::MAX)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parse_fixed_header;
    use alloc::{borrow::ToOwned, vec::Vec};
    use bytes::BytesMut;

    #[test]
    fn unsubscribe_parsing_rejects_zero_packet_identifier() {
        let stream = &[
            0b1010_0010,
            5, // packet type, flags and remaining len
            0x00,
            0x00, // variable header. pkid = 0
            0x00,
            0x01,
            b'a', // payload. topic filter = 'a'
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let unsub_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Unsubscribe::read(fixed_header, unsub_bytes);

        assert!(matches!(packet, Err(Error::PacketIdZero)));
    }

    #[test]
    fn unsubscribe_encoding_rejects_zero_packet_identifier() {
        let unsubscribe = Unsubscribe {
            pkid: 0,
            topics: vec!["a/b".to_owned()],
        };

        let mut buf = BytesMut::new();
        let result = unsubscribe.write(&mut buf);

        assert!(matches!(result, Err(Error::PacketIdZero)));
    }

    #[test]
    fn unsubscribe_parsing_rejects_empty_payload() {
        let mut stream = BytesMut::from(&[0xA2, 0x02, 0x00, 0x01][..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let unsubscribe_bytes = stream.split_to(fixed_header.frame_length()).freeze();

        let result = Unsubscribe::read(fixed_header, unsubscribe_bytes);

        assert!(matches!(result, Err(Error::EmptyUnsubscription)));
    }

    #[test]
    fn unsubscribe_encoding_rejects_empty_payload() {
        let unsubscribe = Unsubscribe {
            pkid: 1,
            topics: Vec::new(),
        };
        let mut buf = BytesMut::from(&b"prefix"[..]);

        let result = unsubscribe.write(&mut buf);

        assert!(matches!(result, Err(Error::EmptyUnsubscription)));
        assert_eq!(&buf[..], b"prefix");
    }

    #[test]
    fn unsubscribe_parsing_rejects_null_character_in_filter() {
        let stream = &[
            0b1010_0010,
            7, // packet type, flags and remaining len
            0x00,
            0x01, // variable header. pkid = 1
            0x00,
            0x03,
            b'a',
            0x00,
            b'b', // payload. topic filter = "a\0b"
        ];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let unsub_bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let packet = Unsubscribe::read(fixed_header, unsub_bytes);

        assert!(matches!(packet, Err(Error::MalformedPacket)));
    }

    #[test]
    fn unsubscribe_encoding_rejects_null_character_in_filter() {
        let unsubscribe = Unsubscribe {
            pkid: 1,
            topics: vec!["a\0b".to_owned()],
        };

        let mut buf = BytesMut::new();
        let result = unsubscribe.write(&mut buf);

        assert!(matches!(result, Err(Error::MalformedPacket)));
    }
}
