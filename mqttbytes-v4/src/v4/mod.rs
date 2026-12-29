#[cfg(any(test, feature = "bench-instrumentation"))]
use super::transactional_write;
#[cfg(feature = "bench-instrumentation")]
use super::{BufMut, write_mqtt_bytes, write_remaining_length};
use super::{BytesMut, Error, FixedHeader, PacketType, QoS, check, fmt};
use alloc::{string::String, vec::Vec};
use bytes::{Buf, Bytes};

#[allow(clippy::missing_errors_doc)]
#[cfg(feature = "codec")]
mod codec;
#[expect(clippy::missing_errors_doc)]
mod connack;
#[expect(clippy::missing_errors_doc)]
mod connect;
#[expect(clippy::missing_errors_doc)]
mod disconnect;
mod encode;
use encode::EncodeRef;
#[expect(clippy::missing_errors_doc)]
mod ping;
#[expect(clippy::missing_errors_doc)]
mod puback;
#[expect(clippy::missing_errors_doc)]
mod pubcomp;
#[expect(clippy::missing_errors_doc)]
mod publish;
#[expect(clippy::missing_errors_doc)]
mod pubrec;
#[expect(clippy::missing_errors_doc)]
mod pubrel;
#[expect(clippy::missing_errors_doc)]
mod suback;
#[expect(clippy::missing_errors_doc)]
mod subscribe;
#[expect(clippy::missing_errors_doc)]
mod unsuback;
#[expect(clippy::missing_errors_doc)]
mod unsubscribe;

#[cfg(feature = "codec")]
pub use codec::*;
pub use connack::*;
pub use connect::*;
pub use disconnect::*;
pub use ping::*;
pub use puback::*;
pub use pubcomp::*;
pub use publish::*;
pub use pubrec::*;
pub use pubrel::*;
pub use suback::*;
pub use subscribe::*;
pub use unsuback::*;
pub use unsubscribe::*;

/// Encapsulates all MQTT packet types
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Connect(Connect),
    ConnAck(ConnAck),
    Publish(Publish),
    PubAck(PubAck),
    PubRec(PubRec),
    PubRel(PubRel),
    PubComp(PubComp),
    Subscribe(Subscribe),
    SubAck(SubAck),
    Unsubscribe(Unsubscribe),
    UnsubAck(UnsubAck),
    PingReq,
    PingResp,
    Disconnect,
}

fn check_frame(header: FixedHeader, frame: &[u8]) -> Result<(), Error> {
    if check(frame.iter(), usize::MAX)? != header || header.frame_length() != frame.len() {
        return Err(Error::IncorrectPacketFormat);
    }
    Ok(())
}

#[inline]
fn ack_body(header: FixedHeader, mut frame: Bytes, byte1: u8) -> Result<Bytes, Error> {
    // A compact ACK has a two-byte header and a two-byte packet ID.
    // Match both headers and the exact length before skipping the general check.
    let compact = frame.len() == 4
        && frame.starts_with(&[byte1, 2])
        && header == FixedHeader::new(byte1, 1, 2);
    if !compact {
        check_frame(header, &frame)?;
        if header.byte1 != byte1 {
            return Err(Error::IncorrectPacketFormat);
        }
    }
    frame.advance(header.header_len);
    Ok(frame)
}

#[inline]
fn read_ack_id(body: &[u8]) -> Result<u16, Error> {
    crate::borrowed::packet_id(&mut mqttbytes_core::ReadCursor::new(body))
}

impl Packet {
    #[must_use]
    pub const fn packet_type(&self) -> PacketType {
        match self {
            Self::Connect(_) => PacketType::Connect,
            Self::ConnAck(_) => PacketType::ConnAck,
            Self::Publish(_) => PacketType::Publish,
            Self::PubAck(_) => PacketType::PubAck,
            Self::PubRec(_) => PacketType::PubRec,
            Self::PubRel(_) => PacketType::PubRel,
            Self::PubComp(_) => PacketType::PubComp,
            Self::Subscribe(_) => PacketType::Subscribe,
            Self::SubAck(_) => PacketType::SubAck,
            Self::Unsubscribe(_) => PacketType::Unsubscribe,
            Self::UnsubAck(_) => PacketType::UnsubAck,
            Self::PingReq => PacketType::PingReq,
            Self::PingResp => PacketType::PingResp,
            Self::Disconnect => PacketType::Disconnect,
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Self::Publish(publish) => publish.size(),
            Self::Subscribe(subscription) => subscription.size(),
            Self::Unsubscribe(unsubscribe) => unsubscribe.size(),
            Self::ConnAck(ack) => ack.size(),
            Self::PubAck(ack) => ack.size(),
            Self::SubAck(ack) => ack.size(),
            Self::UnsubAck(unsuback) => unsuback.size(),
            Self::PubRec(pubrec) => pubrec.size(),
            Self::PubRel(pubrel) => pubrel.size(),
            Self::PubComp(pubcomp) => pubcomp.size(),
            Self::Connect(connect) => connect.size(),
            Self::PingReq => PingReq.size(),
            Self::PingResp => PingResp.size(),
            Self::Disconnect => Disconnect.size(),
        }
    }

    /// Reads the next MQTT v3.1.1 packet from the buffered stream.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet is incomplete, malformed, or exceeds
    /// `max_size`.
    pub fn read(stream: &mut BytesMut, max_size: usize) -> Result<Self, Error> {
        let fixed_header = check(stream.iter(), max_size)?;
        if fixed_header.remaining_len == 0 && matches!(fixed_header.byte1, 0xc0 | 0xd0) {
            stream.advance(fixed_header.frame_length());
            return Ok(if fixed_header.byte1 == 0xc0 {
                Self::PingReq
            } else {
                Self::PingResp
            });
        }

        // These packets can be read in place. Consume exactly one complete
        // frame even when its body is invalid, just as split_to does below.
        let end = fixed_header.frame_length();
        let body = &stream[fixed_header.header_len..end];
        let packet = match fixed_header.byte1 {
            0x40 => read_ack_id(body).map(|pkid| Self::PubAck(PubAck::new(pkid))),
            0x50 => read_ack_id(body).map(|pkid| Self::PubRec(PubRec::new(pkid))),
            0x62 => read_ack_id(body).map(|pkid| Self::PubRel(PubRel::new(pkid))),
            0x70 => read_ack_id(body).map(|pkid| Self::PubComp(PubComp::new(pkid))),
            0xb0 => read_ack_id(body).map(|pkid| Self::UnsubAck(UnsubAck::new(pkid))),
            0x90 => Self::read_suback(body),
            0xa2 => Self::read_unsubscribe(body),
            _ => return Self::read_shared_frame(fixed_header, stream.split_to(end)),
        };
        stream.advance(end);
        packet
    }

    fn read_shared_frame(fixed_header: FixedHeader, mut frame: BytesMut) -> Result<Self, Error> {
        if fixed_header.byte1 >> 4 == PacketType::Publish as u8 {
            let crate::borrowed::PublishRef {
                dup,
                qos,
                retain,
                pkid,
                topic,
                payload,
            } = crate::borrowed::decode_publish_frame(&frame, fixed_header)?;
            let topic_len = topic.len();
            let payload_len = payload.len();
            // Split the validated topic and payload before freezing either range.
            frame.advance(fixed_header.header_len + 2);
            let topic = frame.split_to(topic_len).freeze();
            frame.advance(frame.len() - payload_len);
            return Ok(Self::Publish(Publish {
                dup,
                qos,
                retain,
                pkid: pkid.unwrap_or(0),
                delivery_id: None,
                topic,
                payload: frame.freeze(),
            }));
        }
        let frame = frame.freeze();
        if fixed_header.byte1 >> 4 == PacketType::Subscribe as u8 {
            return Self::read_subscribe(fixed_header, frame);
        }
        let packet = crate::borrowed::decode_frame(&frame, fixed_header)?;
        Ok(Self::from_borrowed(packet, Some(&frame)))
    }

    fn read_subscribe(header: FixedHeader, frame: Bytes) -> Result<Self, Error> {
        let mut filters = Vec::new();
        let pkid = crate::borrowed::visit_subscribe_frame(&frame, header, |view| {
            filters.push(own_subscribe_filter(view));
        })?;
        drop(frame);
        Ok(Self::Subscribe(Subscribe { pkid, filters }))
    }

    fn read_suback(body: &[u8]) -> Result<Self, Error> {
        let (pkid, wire) =
            crate::borrowed::read_suback(&mut mqttbytes_core::ReadCursor::new(body))?;
        let (&first, rest) = wire.split_first().ok_or(Error::PayloadRequired)?;
        let first = SubscribeReasonCode::try_from(first)?;
        // Grow large lists only as their reason codes pass validation.
        let mut return_codes = Vec::with_capacity(wire.len().min(32));
        return_codes.push(first);
        for &reason in rest {
            return_codes.push(SubscribeReasonCode::try_from(reason)?);
        }
        Ok(Self::SubAck(SubAck { pkid, return_codes }))
    }

    fn read_unsubscribe(body: &[u8]) -> Result<Self, Error> {
        let mut topics = Vec::with_capacity(1);
        let view = crate::borrowed::decode_unsubscribe(
            &mut mqttbytes_core::ReadCursor::new(body),
            |topic| topics.push(String::from(topic)),
        )?;
        Ok(Self::Unsubscribe(Unsubscribe {
            pkid: view.pkid,
            topics,
        }))
    }

    // Compatibility entry point for callers who hold a separately parsed header.
    fn read_frame(header: FixedHeader, frame: Bytes, expected: PacketType) -> Result<Self, Error> {
        check_frame(header, &frame)?;
        if header.packet_type()? != expected {
            return Err(Error::IncorrectPacketFormat);
        }
        match header.byte1 {
            0x82 => return Self::read_subscribe(header, frame),
            0x90 => return Self::read_suback(&frame[header.header_len..]),
            0xa2 => return Self::read_unsubscribe(&frame[header.header_len..]),
            _ => {}
        }
        let packet = crate::borrowed::decode_frame(&frame, header)?;
        let output = Self::from_borrowed(packet, Some(&frame));
        drop(frame);
        Ok(output)
    }

    /// Serializes this MQTT v3.1.1 packet into the output buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet cannot be encoded within `max_size` or
    /// violates MQTT encoding limits.
    pub fn write(&self, stream: &mut BytesMut, max_size: usize) -> Result<usize, Error> {
        if max_size != usize::MAX {
            let pkt_size = self.size();
            if pkt_size > max_size {
                return Err(Error::OutgoingPacketTooLarge {
                    pkt_size,
                    max: max_size,
                });
            }
        }

        let view = match self {
            Self::Connect(value) => value.packet_ref()?,
            Self::ConnAck(value) => value.packet_ref()?,
            Self::Publish(value) => return encode::publish(value, stream, max_size),
            Self::PubAck(value) => value.packet_ref()?,
            Self::PubRec(value) => value.packet_ref()?,
            Self::PubRel(value) => value.packet_ref()?,
            Self::PubComp(value) => value.packet_ref()?,
            Self::Subscribe(value) => {
                return crate::borrowed::write_owned_subscribe(
                    value.pkid,
                    &value.filters,
                    stream,
                    max_size,
                );
            }
            Self::SubAck(value) => {
                return crate::borrowed::write_owned_suback(
                    value.pkid,
                    &value.return_codes,
                    stream,
                    max_size,
                );
            }
            Self::Unsubscribe(value) => {
                return crate::borrowed::write_owned_unsubscribe(
                    value.pkid,
                    &value.topics,
                    stream,
                    max_size,
                );
            }
            Self::UnsubAck(value) => value.packet_ref()?,
            Self::PingReq => crate::borrowed::PacketRef::PingReq,
            Self::PingResp => crate::borrowed::PacketRef::PingResp,
            Self::Disconnect => crate::borrowed::PacketRef::Disconnect,
        };
        view.write_owned(stream, max_size)
    }

    pub(crate) fn from_borrowed_copy(packet: crate::borrowed::PacketRef<'_>) -> Self {
        Self::from_borrowed(packet, None)
    }

    fn from_borrowed(packet: crate::borrowed::PacketRef<'_>, frame: Option<&Bytes>) -> Self {
        use crate::borrowed::{ConnectAuthRef, ConnectReturnCodeRef, PacketRef};
        match packet {
            PacketRef::Connect(value) => {
                let last_will = value.last_will.map(|will| LastWill {
                    topic: String::from(will.topic),
                    message: owned_bytes(frame, will.message),
                    qos: will.qos,
                    retain: will.retain,
                });
                let auth = match value.auth {
                    ConnectAuthRef::None => ConnectAuth::None,
                    ConnectAuthRef::Username { username } => ConnectAuth::Username {
                        username: String::from(username),
                    },
                    ConnectAuthRef::UsernamePassword { username, password } => {
                        ConnectAuth::UsernamePassword {
                            username: String::from(username),
                            password: owned_bytes(frame, password),
                        }
                    }
                };
                Self::Connect(Connect {
                    keep_alive: value.keep_alive,
                    client_id: String::from(value.client_id),
                    clean_session: value.clean_session,
                    last_will,
                    auth,
                })
            }
            PacketRef::ConnAck(value) => Self::ConnAck(ConnAck {
                session_present: value.session_present,
                code: match value.code {
                    ConnectReturnCodeRef::Success => ConnectReturnCode::Success,
                    ConnectReturnCodeRef::RefusedProtocolVersion => {
                        ConnectReturnCode::RefusedProtocolVersion
                    }
                    ConnectReturnCodeRef::BadClientId => ConnectReturnCode::BadClientId,
                    ConnectReturnCodeRef::ServiceUnavailable => {
                        ConnectReturnCode::ServiceUnavailable
                    }
                    ConnectReturnCodeRef::BadUserNamePassword => {
                        ConnectReturnCode::BadUserNamePassword
                    }
                    ConnectReturnCodeRef::NotAuthorized => ConnectReturnCode::NotAuthorized,
                },
            }),
            PacketRef::Publish(value) => Self::Publish(own_publish(value, frame)),
            PacketRef::PubAck(value) => Self::PubAck(PubAck { pkid: value.pkid }),
            PacketRef::PubRec(value) => Self::PubRec(PubRec { pkid: value.pkid }),
            PacketRef::PubRel(value) => Self::PubRel(PubRel { pkid: value.pkid }),
            PacketRef::PubComp(value) => Self::PubComp(PubComp { pkid: value.pkid }),
            PacketRef::UnsubAck(value) => Self::UnsubAck(UnsubAck { pkid: value.pkid }),
            PacketRef::Subscribe(value) => Self::Subscribe(Subscribe {
                pkid: value.pkid,
                filters: value
                    .filters
                    .iter()
                    .map(own_subscribe_filter)
                    .collect::<Vec<_>>(),
            }),
            PacketRef::SubAck(value) => Self::SubAck(SubAck {
                pkid: value.pkid,
                return_codes: value
                    .return_codes
                    .iter()
                    .map(SubscribeReasonCode::from_ref)
                    .collect::<Vec<_>>(),
            }),
            PacketRef::Unsubscribe(value) => {
                let mut topics = Vec::with_capacity(1);
                topics.extend(value.topics.iter().map(String::from));
                Self::Unsubscribe(Unsubscribe {
                    pkid: value.pkid,
                    topics,
                })
            }
            PacketRef::PingReq => Self::PingReq,
            PacketRef::PingResp => Self::PingResp,
            PacketRef::Disconnect => Self::Disconnect,
        }
    }
}

fn bytes_range(frame: &Bytes, value: &[u8]) -> Bytes {
    let base = frame.as_ptr() as usize;
    let start = (value.as_ptr() as usize)
        .checked_sub(base)
        .expect("borrowed field belongs to frame");
    frame.slice(start..start + value.len())
}

#[inline]
fn own_publish(value: crate::borrowed::PublishRef<'_>, frame: Option<&Bytes>) -> Publish {
    Publish {
        dup: value.dup,
        qos: value.qos,
        retain: value.retain,
        topic: owned_bytes(frame, value.topic.as_bytes()),
        pkid: value.pkid.unwrap_or(0),
        delivery_id: None,
        payload: if value.payload.is_empty() {
            Bytes::new()
        } else {
            owned_bytes(frame, value.payload)
        },
    }
}

#[inline]
fn own_subscribe_filter(f: crate::borrowed::SubscribeFilterRef<'_>) -> SubscribeFilter {
    SubscribeFilter {
        path: String::from(f.path),
        qos: f.qos,
    }
}

fn owned_bytes(frame: Option<&Bytes>, value: &[u8]) -> Bytes {
    frame.map_or_else(
        || Bytes::copy_from_slice(value),
        |frame| bytes_range(frame, value),
    )
}

/// Return number of remaining length bytes required for encoding length
const fn len_len(len: usize) -> usize {
    mqttbytes_core::primitives::len_len(len)
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::{Error, Packet, transactional_write};

    #[test]
    fn transactional_write_restores_existing_bytes_after_error() {
        let mut stream = BytesMut::from(&b"existing packet"[..]);
        let original = stream.clone();

        let result = transactional_write(&mut stream, |stream| {
            stream.extend_from_slice(b"partial packet");
            Err::<(), _>(Error::MalformedPacket)
        });

        assert!(matches!(result, Err(Error::MalformedPacket)));
        assert_eq!(stream, original);
    }

    #[test]
    fn read_rejects_malformed_pubrel_flags() {
        let mut stream = BytesMut::from(&[0x60, 0x02, 0x00, 0x01][..]);
        let packet = Packet::read(&mut stream, 10);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_malformed_subscribe_flags() {
        let mut stream = BytesMut::from(&[0x80, 0x05, 0x00, 0x01, b'a', 0x00, 0x00][..]);
        let packet = Packet::read(&mut stream, 10);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_malformed_disconnect_flags() {
        let mut stream = BytesMut::from(&[0xE1, 0x00][..]);
        let packet = Packet::read(&mut stream, 10);
        assert!(matches!(packet, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_malformed_reserved_flags_for_all_non_publish_packets() {
        let cases: &[&[u8]] = &[
            &[0x11, 0x00],                   // CONNECT
            &[0x21, 0x02, 0x00, 0x00],       // CONNACK
            &[0x41, 0x02, 0x00, 0x01],       // PUBACK
            &[0x51, 0x02, 0x00, 0x01],       // PUBREC
            &[0x60, 0x02, 0x00, 0x01],       // PUBREL
            &[0x71, 0x02, 0x00, 0x01],       // PUBCOMP
            &[0x80, 0x02, 0x00, 0x01],       // SUBSCRIBE
            &[0x91, 0x03, 0x00, 0x01, 0x00], // SUBACK
            &[0xA0, 0x02, 0x00, 0x01],       // UNSUBSCRIBE
            &[0xB1, 0x02, 0x00, 0x01],       // UNSUBACK
            &[0xC1, 0x00],                   // PINGREQ
            &[0xD1, 0x00],                   // PINGRESP
            &[0xE1, 0x00],                   // DISCONNECT
        ];

        for case in cases {
            let mut stream = BytesMut::from(*case);
            let packet = Packet::read(&mut stream, 10);

            assert!(
                matches!(packet, Err(Error::IncorrectPacketFormat)),
                "accepted malformed fixed-header flags for {case:02X?}: {packet:?}"
            );
        }
    }
}
