use bytes::BytesMut;
use tokio_util::codec::{Decoder, Encoder};

use super::{Error, Packet};

/// MQTT v4 codec
#[derive(Debug, Clone)]
pub struct Codec {
    /// Maximum packet size allowed by client
    pub max_incoming_size: usize,
    /// Maximum packet size allowed by broker
    pub max_outgoing_size: usize,
}

impl Decoder for Codec {
    type Item = Packet;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match Packet::read(src, self.max_incoming_size) {
            Ok(packet) => Ok(Some(packet)),
            Err(Error::InsufficientBytes(b)) => {
                // Get more packets to construct the incomplete packet
                src.reserve(b);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

impl Encoder<Packet> for Codec {
    type Error = Error;

    fn encode(&mut self, item: Packet, dst: &mut BytesMut) -> Result<(), Self::Error> {
        item.write(dst, self.max_outgoing_size)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use bytes::BytesMut;
    use tokio_util::codec::{Decoder, Encoder};

    use super::Codec;
    use crate::{
        Error, QoS,
        v4::{Packet, Publish},
    };

    #[test]
    fn outgoing_max_packet_size_check() {
        let mut buf = BytesMut::new();
        let mut codec = Codec {
            max_incoming_size: 100,
            max_outgoing_size: 200,
        };

        let mut small_publish = Publish::new("hello/world", QoS::AtLeastOnce, vec![1; 100]);
        small_publish.pkid = 1;
        codec
            .encode(Packet::Publish(small_publish), &mut buf)
            .unwrap();

        let large_publish = Publish::new("hello/world", QoS::AtLeastOnce, vec![1; 265]);
        match codec.encode(Packet::Publish(large_publish), &mut buf) {
            Err(Error::OutgoingPacketTooLarge {
                pkt_size: 281,
                max: 200,
            }) => {}
            _ => unreachable!(),
        }
    }

    #[test]
    fn incoming_max_packet_size_check_happens_on_partial_frame() {
        let mut buf = BytesMut::from(&[0x30, 0x14][..]);
        let mut codec = Codec {
            max_incoming_size: 10,
            max_outgoing_size: 200,
        };

        match codec.decode(&mut buf) {
            Err(Error::PayloadSizeLimitExceeded(20)) => {}
            _ => unreachable!(),
        }
    }

    #[test]
    fn disconnect_with_a_body_is_rejected_as_soon_as_the_header_arrives() {
        let mut buf = BytesMut::from(&[0xe0, 1][..]);
        let mut codec = Codec {
            max_incoming_size: 10,
            max_outgoing_size: 200,
        };
        assert!(matches!(
            codec.decode(&mut buf),
            Err(Error::PayloadSizeIncorrect)
        ));
        assert_eq!(buf.as_ref(), &[0xe0, 1]);
    }

    #[test]
    fn large_invalid_puback_length_does_not_reserve_receive_space() {
        let header = [0x40, 0x80, 0x80, 1];
        let mut buffer = BytesMut::from(header.as_slice());
        let capacity = buffer.capacity();
        let mut codec = Codec {
            max_incoming_size: 65_536,
            max_outgoing_size: 200,
        };

        assert!(matches!(
            codec.decode(&mut buffer),
            Err(Error::PayloadSizeIncorrect)
        ));
        assert_eq!(buffer.capacity(), capacity);
        assert_eq!(buffer.as_ref(), &header);
    }
}
