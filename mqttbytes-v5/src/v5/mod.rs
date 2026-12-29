pub use self::{
    auth::{Auth, AuthProperties},
    connack::{ConnAck, ConnAckProperties, ConnectReturnCode},
    connect::{Connect, ConnectAuth, ConnectProperties, LastWill, LastWillProperties},
    disconnect::{Disconnect, DisconnectProperties, DisconnectReasonCode},
    ping::{PingReq, PingResp},
    puback::{PubAck, PubAckProperties, PubAckReason},
    pubcomp::{PubComp, PubCompProperties, PubCompReason},
    publish::{Publish, PublishProperties},
    pubrec::{PubRec, PubRecProperties, PubRecReason},
    pubrel::{PubRel, PubRelProperties, PubRelReason},
    suback::{SubAck, SubAckProperties, SubscribeReasonCode},
    subscribe::{RetainForwardRule, Subscribe, SubscribeFilter, SubscribeProperties},
    unsuback::{UnsubAck, UnsubAckProperties, UnsubAckReason},
    unsubscribe::{Unsubscribe, UnsubscribeProperties},
};
pub use crate::AuthReasonCode;
use crate::borrowed::{self, Location, PropertiesRef, PropertyRef};

use super::{
    Error, FixedHeader, PacketType, QoS, check, len_len, qos, read_mqtt_bytes, read_mqtt_string,
    read_u8, transactional_write, validate_mqtt_string, write_mqtt_bytes, write_mqtt_string,
    write_remaining_length,
};
use alloc::{string::String, vec::Vec};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use mqttbytes_core::ReadCursor;

#[expect(clippy::missing_errors_doc)]
mod auth;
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
use encode::Encode;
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
pub(crate) mod suback;
#[expect(clippy::missing_errors_doc)]
mod subscribe;
#[expect(clippy::missing_errors_doc)]
pub(crate) mod unsuback;
#[expect(clippy::missing_errors_doc)]
mod unsubscribe;

#[cfg(feature = "codec")]
pub use codec::Codec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    Auth(Auth),
    Connect(Connect, Option<LastWill>, ConnectAuth),
    ConnAck(ConnAck),
    Publish(Publish),
    PubAck(PubAck),
    PingReq,
    PingResp,
    Subscribe(Subscribe),
    SubAck(SubAck),
    PubRec(PubRec),
    PubRel(PubRel),
    PubComp(PubComp),
    Unsubscribe(Unsubscribe),
    UnsubAck(UnsubAck),
    Disconnect(Disconnect),
}

impl Packet {
    #[must_use]
    pub const fn packet_type(&self) -> PacketType {
        match self {
            Self::Auth(_) => PacketType::Auth,
            Self::Connect(_, _, _) => PacketType::Connect,
            Self::ConnAck(_) => PacketType::ConnAck,
            Self::Publish(_) => PacketType::Publish,
            Self::PubAck(_) => PacketType::PubAck,
            Self::PingReq => PacketType::PingReq,
            Self::PingResp => PacketType::PingResp,
            Self::Subscribe(_) => PacketType::Subscribe,
            Self::SubAck(_) => PacketType::SubAck,
            Self::PubRec(_) => PacketType::PubRec,
            Self::PubRel(_) => PacketType::PubRel,
            Self::PubComp(_) => PacketType::PubComp,
            Self::Unsubscribe(_) => PacketType::Unsubscribe,
            Self::UnsubAck(_) => PacketType::UnsubAck,
            Self::Disconnect(_) => PacketType::Disconnect,
        }
    }

    /// Reads the next MQTT v5 packet from the buffered stream.
    ///
    /// Call [`Publish::validate_payload_format`] to check the application data
    /// of a PUBLISH that declares UTF-8.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet is incomplete, malformed, or exceeds the
    /// configured packet-size limit.
    pub fn read(stream: &mut BytesMut, max_size: Option<u32>) -> Result<Self, Error> {
        let fixed_header = check(stream.iter(), max_size)?;
        if fixed_header.remaining_len == 0 && matches!(fixed_header.byte1, 0xc0 | 0xd0) {
            stream.advance(fixed_header.frame_length());
            return Ok(if fixed_header.byte1 == 0xc0 {
                Self::PingReq
            } else {
                Self::PingResp
            });
        }
        let end = fixed_header.frame_length();
        if fixed_header.byte1 >> 4 == PacketType::Publish as u8 {
            return Self::read_publish(fixed_header, stream.split_to(end).freeze());
        }
        if matches!(fixed_header.byte1, 0x10 | 0x20 | 0xf0) {
            return Self::read_with_shared_bytes(fixed_header, &stream.split_to(end).freeze());
        }
        let packet = Self::read_control(fixed_header, &stream[fixed_header.header_len..end]);
        stream.advance(end);
        packet
    }

    #[inline]
    fn read_publish(header: FixedHeader, mut frame: Bytes) -> Result<Self, Error> {
        let mut properties = None;
        let crate::borrowed::PublishRef {
            dup,
            qos,
            retain,
            pkid,
            topic,
            payload,
            ..
        } = crate::borrowed::visit_publish_frame(&frame, header, |property| {
            PublishProperties::add(&mut properties, property, Some(&frame));
        })
        .map_err(map_borrowed_error)?;
        let length = payload.len();
        let topic = bytes_range(&frame, topic.as_bytes());
        frame.advance(frame.len() - length);
        Ok(Self::Publish(Publish {
            dup,
            qos,
            retain,
            pkid: pkid.unwrap_or(0),
            delivery_id: None,
            topic,
            payload: frame,
            properties,
        }))
    }

    #[inline(never)]
    fn read_with_shared_bytes(header: FixedHeader, frame: &Bytes) -> Result<Self, Error> {
        let mut cursor = ReadCursor::new(&frame[header.header_len..]);
        match header.packet_type()? {
            PacketType::Connect => {
                let mut properties = None;
                let mut will_properties = None;
                let view = borrowed::decode_connect(
                    &mut cursor,
                    |p| ConnectProperties::add(&mut properties, p, Some(frame)),
                    |p| LastWillProperties::add(&mut will_properties, p, Some(frame)),
                )?;
                Ok(own_connect(view, properties, will_properties, Some(frame)))
            }
            PacketType::ConnAck => {
                let mut properties = None;
                let view = borrowed::decode_connack(&mut cursor, |p| {
                    ConnAckProperties::add(&mut properties, p, Some(frame));
                })?;
                Ok(Self::ConnAck(ConnAck {
                    session_present: view.session_present,
                    code: connect_reason(view.reason)?,
                    properties,
                }))
            }
            PacketType::Auth => {
                let mut properties = None;
                let (code, _) = borrowed::decode_auth(&mut cursor, |p| {
                    AuthProperties::add(&mut properties, p, Some(frame));
                })?;
                Ok(Self::Auth(Auth { code, properties }))
            }
            _ => unreachable!("packet type without shared byte fields"),
        }
    }

    fn read_control(header: FixedHeader, body: &[u8]) -> Result<Self, Error> {
        let mut cursor = ReadCursor::new(body);
        let ty = header.packet_type()?;
        Ok(match ty {
            PacketType::PubAck | PacketType::PubRec | PacketType::PubRel | PacketType::PubComp => {
                let mut properties = None;
                let ack = borrowed::decode_ack(&mut cursor, ty, |p| {
                    AckPropertyValues::add(&mut properties, p, None);
                })?;
                let pkid = ack.pkid;
                match ty {
                    PacketType::PubAck => Self::PubAck(PubAck {
                        pkid,
                        reason: puback_reason(ack.reason)?,
                        properties: properties.map(Into::into),
                    }),
                    PacketType::PubRec => Self::PubRec(PubRec {
                        pkid,
                        reason: pubrec_reason(ack.reason)?,
                        properties: properties.map(Into::into),
                    }),
                    PacketType::PubRel => Self::PubRel(PubRel {
                        pkid,
                        reason: pubrel_reason(ack.reason)?,
                        properties: properties.map(Into::into),
                    }),
                    _ => Self::PubComp(PubComp {
                        pkid,
                        reason: pubcomp_reason(ack.reason)?,
                        properties: properties.map(Into::into),
                    }),
                }
            }
            PacketType::Subscribe => {
                let mut filters = Vec::new();
                let mut properties = None;
                let view = borrowed::decode_subscribe(
                    &mut cursor,
                    |p| SubscribeProperties::add(&mut properties, p, None),
                    |filter| filters.push(own_subscribe_filter(filter)),
                )?;
                Self::Subscribe(Subscribe {
                    pkid: view.pkid,
                    filters,
                    properties,
                })
            }
            PacketType::SubAck => {
                let (pkid, return_codes, properties) =
                    read_reason_ack(&mut cursor, Location::SubAck)?;
                Self::SubAck(SubAck {
                    pkid,
                    return_codes,
                    properties: properties.map(Into::into),
                })
            }
            PacketType::Unsubscribe => {
                let mut filters = Vec::with_capacity(1);
                let mut properties = None;
                let view = borrowed::decode_unsubscribe(
                    &mut cursor,
                    |p| UnsubscribeProperties::add(&mut properties, p, None),
                    |filter| filters.push(String::from(filter)),
                )?;
                Self::Unsubscribe(Unsubscribe {
                    pkid: view.pkid,
                    filters,
                    properties,
                })
            }
            PacketType::UnsubAck => {
                let (pkid, reasons, properties) = read_reason_ack(&mut cursor, Location::UnsubAck)?;
                Self::UnsubAck(UnsubAck {
                    pkid,
                    reasons,
                    properties: properties.map(Into::into),
                })
            }
            PacketType::Disconnect => {
                let mut properties = None;
                let (reason, _) = borrowed::decode_disconnect(&mut cursor, |p| {
                    DisconnectProperties::add(&mut properties, p, None);
                })?;
                Self::Disconnect(Disconnect {
                    reason_code: DisconnectReasonCode::try_from(reason)?,
                    properties,
                })
            }
            PacketType::PingReq | PacketType::PingResp => {
                if !body.is_empty() {
                    return Err(Error::PayloadSizeIncorrect);
                }
                if matches!(ty, PacketType::PingReq) {
                    Self::PingReq
                } else {
                    Self::PingResp
                }
            }
            _ => unreachable!("packet type with shared byte fields"),
        })
    }

    // Compatibility entry point for callers who hold a separately parsed header.
    fn read_frame(header: FixedHeader, frame: Bytes, expected: PacketType) -> Result<Self, Error> {
        check_frame(header, &frame)?;
        if header.packet_type()? != expected {
            return Err(Error::IncorrectPacketFormat);
        }
        if header.byte1 >> 4 == PacketType::Publish as u8 {
            return Self::read_publish(header, frame);
        }
        if matches!(header.byte1, 0x10 | 0x20 | 0xf0) {
            return Self::read_with_shared_bytes(header, &frame);
        }
        Self::read_control(header, &frame[header.header_len..])
    }

    pub(crate) fn from_borrowed_copy(
        packet: crate::borrowed::PacketRef<'_>,
    ) -> Result<Self, Error> {
        Self::from_borrowed(packet, None)
    }

    /// Serializes this MQTT v5 packet into the output buffer.
    ///
    /// For a PUBLISH with Payload Format Indicator 1, the caller must supply
    /// valid UTF-8. The application payload is written verbatim.
    ///
    /// A DISCONNECT without properties can use fewer bytes than [`Self::size`]
    /// when necessary to fit the peer's packet-size limit.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet cannot be encoded within the configured
    /// packet-size limit or violates MQTT encoding rules.
    pub fn write(&self, write: &mut BytesMut, max_size: Option<u32>) -> Result<usize, Error> {
        if let Some(max) = max_size {
            let pkt_size = self.size();
            if pkt_size > max as usize {
                // A four-byte DISCONNECT contains just a reason and a zero
                // Property Length. MQTT 5 §3.14.2.2.1 permits omitting the latter.
                if let Self::Disconnect(disconnect) = self
                    && pkt_size == 4
                {
                    return disconnect.encode(write, max_size);
                }
                return Err(Error::OutgoingPacketTooLarge {
                    pkt_size: u32::try_from(pkt_size).unwrap_or(u32::MAX),
                    max,
                });
            }
        }

        match self {
            Self::Auth(value) => value.encode(write, max_size),
            Self::Publish(value) => value.encode(write, max_size),
            Self::Subscribe(value) => value.encode(write, max_size),
            Self::Unsubscribe(value) => value.encode(write, max_size),
            Self::ConnAck(value) => value.encode(write, max_size),
            Self::PubAck(value) => value.encode(write, max_size),
            Self::SubAck(value) => value.encode(write, max_size),
            Self::UnsubAck(value) => value.encode(write, max_size),
            Self::PubRec(value) => value.encode(write, max_size),
            Self::PubRel(value) => value.encode(write, max_size),
            Self::PubComp(value) => value.encode(write, max_size),
            Self::Disconnect(value) => value.encode(write, max_size),
            Self::Connect(value, will, auth) => {
                encode::connect(value, will.as_ref(), auth, write, max_size)
            }
            Self::PingReq => crate::borrowed::PacketRef::PingReq.write_owned(write, max_size),
            Self::PingResp => crate::borrowed::PacketRef::PingResp.write_owned(write, max_size),
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Self::Auth(auth) => auth.size(),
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
            Self::Connect(connect, will, auth) => connect.size(will, auth),
            Self::PingReq => PingReq.size(),
            Self::PingResp => PingResp.size(),
            Self::Disconnect(disconnect) => disconnect.size(),
        }
    }

    fn from_borrowed(
        packet: crate::borrowed::PacketRef<'_>,
        frame: Option<&Bytes>,
    ) -> Result<Self, Error> {
        use crate::borrowed::PacketRef;
        Ok(match packet {
            PacketRef::Connect(value) => own_connect(
                value,
                connect_properties(value.properties, frame),
                value
                    .last_will
                    .and_then(|will| will_properties(will.properties, frame)),
                frame,
            ),
            PacketRef::ConnAck(value) => Self::ConnAck(ConnAck {
                session_present: value.session_present,
                code: connect_reason(value.reason)?,
                properties: connack_properties(value.properties, frame),
            }),
            PacketRef::Publish(value) => Self::Publish(own_publish(value, frame)),
            PacketRef::PubAck(value) => Self::PubAck(PubAck {
                pkid: value.pkid,
                reason: puback_reason(value.reason)?,
                properties: puback_properties(value.properties),
            }),
            PacketRef::PubRec(value) => Self::PubRec(PubRec {
                pkid: value.pkid,
                reason: pubrec_reason(value.reason)?,
                properties: pubrec_properties(value.properties),
            }),
            PacketRef::PubRel(value) => Self::PubRel(PubRel {
                pkid: value.pkid,
                reason: pubrel_reason(value.reason)?,
                properties: pubrel_properties(value.properties),
            }),
            PacketRef::PubComp(value) => Self::PubComp(PubComp {
                pkid: value.pkid,
                reason: pubcomp_reason(value.reason)?,
                properties: pubcomp_properties(value.properties),
            }),
            PacketRef::Subscribe(value) => Self::Subscribe(Subscribe {
                pkid: value.pkid,
                filters: value.filters.iter().map(own_subscribe_filter).collect(),
                properties: subscribe_properties(value.properties),
            }),
            PacketRef::SubAck(value) => Self::SubAck(SubAck {
                pkid: value.pkid,
                return_codes: value
                    .reasons
                    .iter()
                    .map(subscribe_reason)
                    .collect::<Result<Vec<_>, _>>()?,
                properties: suback_properties(value.properties),
            }),
            PacketRef::Unsubscribe(value) => {
                let mut filters = Vec::with_capacity(1);
                filters.extend(value.filters.iter().map(String::from));
                Self::Unsubscribe(Unsubscribe {
                    pkid: value.pkid,
                    filters,
                    properties: unsubscribe_properties(value.properties),
                })
            }
            PacketRef::UnsubAck(value) => Self::UnsubAck(UnsubAck {
                pkid: value.pkid,
                reasons: value
                    .reasons
                    .iter()
                    .map(unsuback_reason)
                    .collect::<Result<Vec<_>, _>>()?,
                properties: unsuback_properties(value.properties),
            }),
            PacketRef::PingReq => Self::PingReq,
            PacketRef::PingResp => Self::PingResp,
            PacketRef::Disconnect(value) => Self::Disconnect(Disconnect {
                reason_code: DisconnectReasonCode::try_from(value.reason)?,
                properties: disconnect_properties(value.properties),
            }),
            PacketRef::Auth(value) => Self::Auth(Auth {
                code: AuthReasonCode::from_wire(value.reason)
                    .ok_or(Error::InvalidReason(value.reason))?,
                properties: auth_properties(value.properties, frame),
            }),
        })
    }
}

fn check_frame(header: FixedHeader, frame: &[u8]) -> Result<(), Error> {
    if check(frame.iter(), None)? != header || header.frame_length() != frame.len() {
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

fn read_extended_ack(
    header: FixedHeader,
    cursor: &mut ReadCursor<'_>,
) -> Result<(u16, u8, Option<AckPropertyValues>), Error> {
    let mut properties = None;
    let ack = borrowed::decode_ack(cursor, header.packet_type()?, |p| {
        AckPropertyValues::add(&mut properties, p, None);
    })?;
    Ok((ack.pkid, ack.reason, properties))
}

#[inline]
fn read_reason_ack<T: TryFrom<u8, Error = Error>>(
    cursor: &mut ReadCursor<'_>,
    loc: Location,
) -> Result<(u16, Vec<T>, Option<AckPropertyValues>), Error> {
    let mut properties = None;
    let (pkid, _, wire) = borrowed::read_reason_ack(cursor, loc, |p| {
        AckPropertyValues::add(&mut properties, p, None);
    })?;
    let (&first, rest) = wire.split_first().ok_or(Error::PayloadRequired)?;
    let first = T::try_from(first)?;
    // Keep small batches to one allocation. Grow larger lists as entries are validated.
    let mut reasons = Vec::with_capacity(wire.len().min(32));
    reasons.push(first);
    for &reason in rest {
        reasons.push(T::try_from(reason)?);
    }
    Ok((pkid, reasons, properties))
}

// Low-level compatibility readers consume only the declared property section.
fn read_properties<T: CollectProperties>(
    bytes: &mut Bytes,
    location: crate::borrowed::Location,
) -> Result<Option<T>, Error> {
    let mut cursor = mqttbytes_core::ReadCursor::new(bytes);
    let mut properties = None;
    crate::borrowed::read_owned_property_section(&mut cursor, location, |property| {
        T::add(&mut properties, property, Some(bytes));
    })?;
    bytes.advance(cursor.position());
    Ok(properties)
}

fn read_ack_properties<T: From<AckPropertyValues>>(
    bytes: &mut Bytes,
    location: Location,
) -> Result<Option<T>, Error> {
    Ok(read_properties::<AckPropertyValues>(bytes, location)?.map(Into::into))
}

#[cfg_attr(
    not(feature = "std"),
    allow(
        clippy::missing_const_for_fn,
        reason = "The std error can own an I/O error"
    )
)]
fn map_borrowed_error(error: Error) -> Error {
    match error {
        Error::TopicAliasInvalid => {
            Error::ProtocolViolation(DisconnectReasonCode::TopicAliasInvalid)
        }
        error => error,
    }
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
        properties: publish_properties(value.properties, frame),
    }
}

fn own_connect(
    value: crate::borrowed::ConnectRef<'_>,
    properties: Option<ConnectProperties>,
    will_properties: Option<LastWillProperties>,
    frame: Option<&Bytes>,
) -> Packet {
    use crate::borrowed::ConnectAuthRef;
    let will = value.last_will.map(|will| LastWill {
        topic: owned_bytes(frame, will.topic.as_bytes()),
        message: owned_bytes(frame, will.message),
        qos: will.qos,
        retain: will.retain,
        properties: will_properties,
    });
    let auth = match value.auth {
        ConnectAuthRef::None => ConnectAuth::None,
        ConnectAuthRef::Username { username } => ConnectAuth::Username {
            username: String::from(username),
        },
        ConnectAuthRef::Password { password } => ConnectAuth::Password {
            password: owned_bytes(frame, password),
        },
        ConnectAuthRef::UsernamePassword { username, password } => ConnectAuth::UsernamePassword {
            username: String::from(username),
            password: owned_bytes(frame, password),
        },
    };
    Packet::Connect(
        Connect {
            keep_alive: value.keep_alive,
            client_id: String::from(value.client_id),
            clean_start: value.clean_start,
            properties,
        },
        will,
        auth,
    )
}

#[inline]
fn own_subscribe_filter(filter: crate::borrowed::SubscribeFilterRef<'_>) -> SubscribeFilter {
    SubscribeFilter {
        path: String::from(filter.path),
        qos: filter.qos,
        nolocal: filter.nolocal,
        preserve_retain: filter.preserve_retain,
        retain_forward_rule: match filter.retain_forward_rule {
            0 => RetainForwardRule::OnEverySubscribe,
            1 => RetainForwardRule::OnNewSubscribe,
            _ => RetainForwardRule::Never,
        },
    }
}

fn owned_bytes(frame: Option<&Bytes>, value: &[u8]) -> Bytes {
    frame.map_or_else(
        || Bytes::copy_from_slice(value),
        |frame| bytes_range(frame, value),
    )
}

trait CollectProperties: Sized {
    fn empty() -> Self;

    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>);

    #[inline]
    fn add(target: &mut Option<Self>, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        target.get_or_insert_with(Self::empty).push(property, frame);
    }

    fn collect(properties: PropertiesRef<'_>, frame: Option<&Bytes>) -> Option<Self> {
        let mut result = None;
        for property in &properties {
            Self::add(&mut result, property, frame);
        }
        result
    }
}

#[derive(Default)]
struct AckPropertyValues {
    reason_string: Option<String>,
    user_properties: Vec<(String, String)>,
}

impl CollectProperties for AckPropertyValues {
    fn empty() -> Self {
        Self::default()
    }

    #[inline]
    fn push(&mut self, property: PropertyRef<'_>, _frame: Option<&Bytes>) {
        match property {
            PropertyRef::ReasonString(value) => self.reason_string = Some(value.into()),
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            _ => unreachable!("acknowledgement properties were validated"),
        }
    }
}

fn connect_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
    frame: Option<&Bytes>,
) -> Option<ConnectProperties> {
    ConnectProperties::collect(properties, frame)
}

impl CollectProperties for ConnectProperties {
    fn empty() -> Self {
        Self::new()
    }

    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        match property {
            PropertyRef::SessionExpiryInterval(value) => {
                self.session_expiry_interval = Some(value);
            }
            PropertyRef::ReceiveMaximum(value) => self.receive_maximum = Some(value),
            PropertyRef::MaximumPacketSize(value) => self.max_packet_size = Some(value),
            PropertyRef::TopicAliasMaximum(value) => self.topic_alias_max = Some(value),
            PropertyRef::RequestResponseInformation(value) => {
                self.request_response_info = Some(value);
            }
            PropertyRef::RequestProblemInformation(value) => {
                self.request_problem_info = Some(value);
            }
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            PropertyRef::AuthenticationMethod(value) => {
                self.authentication_method = Some(value.into());
            }
            PropertyRef::AuthenticationData(value) => {
                self.authentication_data = Some(owned_bytes(frame, value));
            }
            _ => unreachable!("CONNECT properties were validated"),
        }
    }
}

fn will_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
    frame: Option<&Bytes>,
) -> Option<LastWillProperties> {
    LastWillProperties::collect(properties, frame)
}

impl CollectProperties for LastWillProperties {
    fn empty() -> Self {
        Self {
            delay_interval: None,
            payload_format_indicator: None,
            message_expiry_interval: None,
            content_type: None,
            response_topic: None,
            correlation_data: None,
            user_properties: Vec::new(),
        }
    }

    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        match property {
            PropertyRef::WillDelayInterval(value) => self.delay_interval = Some(value),
            PropertyRef::PayloadFormatIndicator(value) => {
                self.payload_format_indicator = Some(value);
            }
            PropertyRef::MessageExpiryInterval(value) => {
                self.message_expiry_interval = Some(value);
            }
            PropertyRef::ContentType(value) => self.content_type = Some(value.into()),
            PropertyRef::ResponseTopic(value) => self.response_topic = Some(value.into()),
            PropertyRef::CorrelationData(value) => {
                self.correlation_data = Some(owned_bytes(frame, value));
            }
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            _ => unreachable!("Will properties were validated"),
        }
    }
}

fn connack_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
    frame: Option<&Bytes>,
) -> Option<ConnAckProperties> {
    ConnAckProperties::collect(properties, frame)
}

impl CollectProperties for ConnAckProperties {
    fn empty() -> Self {
        Self {
            session_expiry_interval: None,
            receive_max: None,
            max_qos: None,
            retain_available: None,
            max_packet_size: None,
            assigned_client_identifier: None,
            topic_alias_max: None,
            reason_string: None,
            user_properties: Vec::new(),
            wildcard_subscription_available: None,
            subscription_identifiers_available: None,
            shared_subscription_available: None,
            server_keep_alive: None,
            response_information: None,
            server_reference: None,
            authentication_method: None,
            authentication_data: None,
        }
    }

    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        match property {
            PropertyRef::SessionExpiryInterval(v) => self.session_expiry_interval = Some(v),
            PropertyRef::ReceiveMaximum(v) => self.receive_max = Some(v),
            PropertyRef::MaximumQos(v) => self.max_qos = Some(v),
            PropertyRef::RetainAvailable(v) => self.retain_available = Some(v),
            PropertyRef::MaximumPacketSize(v) => self.max_packet_size = Some(v),
            PropertyRef::AssignedClientIdentifier(v) => {
                self.assigned_client_identifier = Some(v.into());
            }
            PropertyRef::TopicAliasMaximum(v) => self.topic_alias_max = Some(v),
            PropertyRef::ReasonString(v) => self.reason_string = Some(v.into()),
            PropertyRef::UserProperty(k, v) => self.user_properties.push((k.into(), v.into())),
            PropertyRef::WildcardSubscriptionAvailable(v) => {
                self.wildcard_subscription_available = Some(v);
            }
            PropertyRef::SubscriptionIdentifiersAvailable(v) => {
                self.subscription_identifiers_available = Some(v);
            }
            PropertyRef::SharedSubscriptionAvailable(v) => {
                self.shared_subscription_available = Some(v);
            }
            PropertyRef::ServerKeepAlive(v) => self.server_keep_alive = Some(v),
            PropertyRef::ResponseInformation(v) => self.response_information = Some(v.into()),
            PropertyRef::ServerReference(v) => self.server_reference = Some(v.into()),
            PropertyRef::AuthenticationMethod(v) => self.authentication_method = Some(v.into()),
            PropertyRef::AuthenticationData(v) => {
                self.authentication_data = Some(owned_bytes(frame, v));
            }
            _ => unreachable!("CONNACK properties were validated"),
        }
    }
}

#[inline]
fn publish_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
    frame: Option<&Bytes>,
) -> Option<PublishProperties> {
    PublishProperties::collect(properties, frame)
}

impl CollectProperties for PublishProperties {
    fn empty() -> Self {
        Self::default()
    }

    #[inline]
    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        match property {
            PropertyRef::PayloadFormatIndicator(v) => self.payload_format_indicator = Some(v),
            PropertyRef::MessageExpiryInterval(v) => self.message_expiry_interval = Some(v),
            PropertyRef::TopicAlias(v) => self.topic_alias = Some(v),
            PropertyRef::ResponseTopic(v) => self.response_topic = Some(v.into()),
            PropertyRef::CorrelationData(v) => self.correlation_data = Some(owned_bytes(frame, v)),
            PropertyRef::UserProperty(k, v) => self.user_properties.push((k.into(), v.into())),
            PropertyRef::SubscriptionIdentifier(v) => self.subscription_identifiers.push(v),
            PropertyRef::ContentType(v) => self.content_type = Some(v.into()),
            _ => unreachable!("PUBLISH properties were validated"),
        }
    }
}

macro_rules! ack_properties {
    ($name:ident, $ty:ident) => {
        fn $name(properties: PropertiesRef<'_>) -> Option<$ty> {
            AckPropertyValues::collect(properties, None).map(Into::into)
        }

        impl From<AckPropertyValues> for $ty {
            fn from(values: AckPropertyValues) -> Self {
                Self {
                    reason_string: values.reason_string,
                    user_properties: values.user_properties,
                }
            }
        }
    };
}
ack_properties!(puback_properties, PubAckProperties);
ack_properties!(pubrec_properties, PubRecProperties);
ack_properties!(pubrel_properties, PubRelProperties);
ack_properties!(pubcomp_properties, PubCompProperties);
ack_properties!(suback_properties, SubAckProperties);
ack_properties!(unsuback_properties, UnsubAckProperties);

fn subscribe_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
) -> Option<SubscribeProperties> {
    SubscribeProperties::collect(properties, None)
}

impl CollectProperties for SubscribeProperties {
    fn empty() -> Self {
        Self {
            id: None,
            user_properties: Vec::new(),
        }
    }

    fn push(&mut self, property: PropertyRef<'_>, _frame: Option<&Bytes>) {
        match property {
            PropertyRef::SubscriptionIdentifier(value) => self.id = Some(value),
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            _ => unreachable!("SUBSCRIBE properties were validated"),
        }
    }
}

fn unsubscribe_properties(properties: PropertiesRef<'_>) -> Option<UnsubscribeProperties> {
    UnsubscribeProperties::collect(properties, None)
}

impl CollectProperties for UnsubscribeProperties {
    fn empty() -> Self {
        Self {
            user_properties: Vec::new(),
        }
    }

    fn push(&mut self, property: PropertyRef<'_>, _frame: Option<&Bytes>) {
        match property {
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            _ => unreachable!("UNSUBSCRIBE properties were validated"),
        }
    }
}

fn disconnect_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
) -> Option<DisconnectProperties> {
    DisconnectProperties::collect(properties, None)
}

impl CollectProperties for DisconnectProperties {
    fn empty() -> Self {
        Self {
            session_expiry_interval: None,
            reason_string: None,
            user_properties: Vec::new(),
            server_reference: None,
        }
    }

    fn push(&mut self, property: PropertyRef<'_>, _frame: Option<&Bytes>) {
        match property {
            PropertyRef::SessionExpiryInterval(value) => {
                self.session_expiry_interval = Some(value);
            }
            PropertyRef::ReasonString(value) => self.reason_string = Some(value.into()),
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            PropertyRef::ServerReference(value) => self.server_reference = Some(value.into()),
            _ => unreachable!("DISCONNECT properties were validated"),
        }
    }
}

fn auth_properties(
    properties: crate::borrowed::PropertiesRef<'_>,
    frame: Option<&Bytes>,
) -> Option<AuthProperties> {
    AuthProperties::collect(properties, frame)
}

impl CollectProperties for AuthProperties {
    fn empty() -> Self {
        Self::default()
    }

    fn push(&mut self, property: PropertyRef<'_>, frame: Option<&Bytes>) {
        match property {
            PropertyRef::AuthenticationMethod(value) => self.method = Some(value.into()),
            PropertyRef::AuthenticationData(value) => self.data = Some(owned_bytes(frame, value)),
            PropertyRef::ReasonString(value) => self.reason = Some(value.into()),
            PropertyRef::UserProperty(key, value) => {
                self.user_properties.push((key.into(), value.into()));
            }
            _ => unreachable!("AUTH properties were validated"),
        }
    }
}

const fn connect_reason(value: u8) -> Result<ConnectReturnCode, Error> {
    Ok(match value {
        0 => ConnectReturnCode::Success,
        128 => ConnectReturnCode::UnspecifiedError,
        129 => ConnectReturnCode::MalformedPacket,
        130 => ConnectReturnCode::ProtocolError,
        131 => ConnectReturnCode::ImplementationSpecificError,
        132 => ConnectReturnCode::UnsupportedProtocolVersion,
        133 => ConnectReturnCode::ClientIdentifierNotValid,
        134 => ConnectReturnCode::BadUserNamePassword,
        135 => ConnectReturnCode::NotAuthorized,
        136 => ConnectReturnCode::ServerUnavailable,
        137 => ConnectReturnCode::ServerBusy,
        138 => ConnectReturnCode::Banned,
        140 => ConnectReturnCode::BadAuthenticationMethod,
        144 => ConnectReturnCode::TopicNameInvalid,
        149 => ConnectReturnCode::PacketTooLarge,
        151 => ConnectReturnCode::QuotaExceeded,
        153 => ConnectReturnCode::PayloadFormatInvalid,
        154 => ConnectReturnCode::RetainNotSupported,
        155 => ConnectReturnCode::QoSNotSupported,
        156 => ConnectReturnCode::UseAnotherServer,
        157 => ConnectReturnCode::ServerMoved,
        159 => ConnectReturnCode::ConnectionRateExceeded,
        other => return Err(Error::InvalidConnectReturnCode(other)),
    })
}

macro_rules! reason_map {
    ($name:ident, $ty:ident, {$($value:literal => $variant:ident),+ $(,)?}) => {
        const fn $name(value: u8) -> Result<$ty, Error> {
            Ok(match value { $($value => $ty::$variant,)+ other => return Err(Error::InvalidConnectReturnCode(other)) })
        }
    };
}
reason_map!(puback_reason, PubAckReason, {0=>Success,16=>NoMatchingSubscribers,128=>UnspecifiedError,131=>ImplementationSpecificError,135=>NotAuthorized,144=>TopicNameInvalid,145=>PacketIdentifierInUse,151=>QuotaExceeded,153=>PayloadFormatInvalid});
reason_map!(pubrec_reason, PubRecReason, {0=>Success,16=>NoMatchingSubscribers,128=>UnspecifiedError,131=>ImplementationSpecificError,135=>NotAuthorized,144=>TopicNameInvalid,145=>PacketIdentifierInUse,151=>QuotaExceeded,153=>PayloadFormatInvalid});
reason_map!(pubrel_reason, PubRelReason, {0=>Success,146=>PacketIdentifierNotFound});
reason_map!(pubcomp_reason, PubCompReason, {0=>Success,146=>PacketIdentifierNotFound});
fn unsuback_reason(value: u8) -> Result<UnsubAckReason, Error> {
    UnsubAckReason::try_from(value)
}

const fn subscribe_reason(value: u8) -> Result<SubscribeReasonCode, Error> {
    Ok(match value {
        0 => SubscribeReasonCode::Success(QoS::AtMostOnce),
        1 => SubscribeReasonCode::Success(QoS::AtLeastOnce),
        2 => SubscribeReasonCode::Success(QoS::ExactlyOnce),
        128 => SubscribeReasonCode::Unspecified,
        131 => SubscribeReasonCode::ImplementationSpecific,
        135 => SubscribeReasonCode::NotAuthorized,
        143 => SubscribeReasonCode::TopicFilterInvalid,
        145 => SubscribeReasonCode::PkidInUse,
        151 => SubscribeReasonCode::QuotaExceeded,
        158 => SubscribeReasonCode::SharedSubscriptionsNotSupported,
        161 => SubscribeReasonCode::SubscriptionIdNotSupported,
        162 => SubscribeReasonCode::WildcardSubscriptionsNotSupported,
        other => return Err(Error::InvalidSubscribeReasonCode(other)),
    })
}

fn bytes_range(frame: &bytes::Bytes, value: &[u8]) -> bytes::Bytes {
    let start = (value.as_ptr() as usize).saturating_sub(frame.as_ptr() as usize);
    frame.slice(start..start + value.len())
}

#[cfg(test)]
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropertyType {
    AssignedClientIdentifier = 18,
    ServerKeepAlive = 19,
    RequestProblemInformation = 23,
    WillDelayInterval = 24,
    RequestResponseInformation = 25,
    MaximumQos = 36,
    RetainAvailable = 37,
    UserProperty = 38,
    WildcardSubscriptionAvailable = 40,
    SubscriptionIdentifierAvailable = 41,
    SharedSubscriptionAvailable = 42,
}

/// Validates that the fixed-header flag bits match the expected values for
/// the given packet type, as required by [MQTT-2.1.3-1].
///
/// | Packet type        | Expected flags |
/// |-------------------|---------------|
/// | PUBLISH           | any (flags carry meaning) |
/// | PUBREL            | 0b0010 |
/// | SUBSCRIBE         | 0b0010 |
/// | UNSUBSCRIBE       | 0b0010 |
/// | All others        | 0b0000 |
///
/// [MQTT-2.1.3-1]: https://docs.oasis-open.org/mqtt/mqtt/v5.0/os/mqtt-v5.0-os.html#_Toc353481062
#[cfg(test)]
const fn validate_fixed_header_flags(packet_type: PacketType, byte1: u8) -> Result<(), Error> {
    let flags = byte1 & 0x0F;
    let valid = match packet_type {
        PacketType::Publish => true,
        PacketType::PubRel | PacketType::Subscribe | PacketType::Unsubscribe => flags == 0b0010,
        PacketType::Connect
        | PacketType::ConnAck
        | PacketType::PubAck
        | PacketType::PubRec
        | PacketType::PubComp
        | PacketType::SubAck
        | PacketType::UnsubAck
        | PacketType::PingReq
        | PacketType::PingResp
        | PacketType::Disconnect
        | PacketType::Auth => flags == 0,
    };

    if valid {
        Ok(())
    } else {
        Err(Error::IncorrectPacketFormat)
    }
}

#[cfg(test)]
mod test {
    pub const USER_PROP_KEY: &str = "property";
    pub const USER_PROP_VAL: &str = "a value thats really long............................................................................................................";
}

#[cfg(test)]
mod tests {
    use alloc::{borrow::ToOwned, vec};
    use bytes::{Bytes, BytesMut};

    use super::{
        Auth, AuthReasonCode, ConnAck, Connect, ConnectAuth, ConnectProperties, ConnectReturnCode,
        Disconnect, DisconnectReasonCode, Error, Packet, PacketType, PubAck, PubAckReason, PubComp,
        PubCompReason, PubRec, PubRecReason, PubRel, PubRelReason, Publish, QoS, SubAck, Subscribe,
        SubscribeFilter, SubscribeReasonCode, UnsubAck, UnsubAckReason, Unsubscribe,
        transactional_write, validate_fixed_header_flags,
    };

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

    fn assert_packet_bytes_round_trip(packet: &Packet, expected: &[u8]) {
        let mut encoded = BytesMut::new();
        packet.write(&mut encoded, None).unwrap();

        assert_eq!(&encoded[..], expected);

        let decoded = Packet::read(&mut encoded, None).unwrap();
        assert_eq!(&decoded, packet);
        assert!(encoded.is_empty());
    }

    #[test]
    fn property_bearing_packets_emit_and_read_explicit_zero_property_lengths() {
        assert_packet_bytes_round_trip(
            &Packet::Connect(
                Connect {
                    keep_alive: 60,
                    client_id: "c".into(),
                    clean_start: true,
                    properties: None,
                },
                None,
                ConnectAuth::None,
            ),
            &[
                0x10, 0x0E, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x05, 0x02, 0x00, 0x3C, 0x00, 0x00,
                0x01, b'c',
            ],
        );
        assert_packet_bytes_round_trip(
            &Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }),
            &[0x20, 0x03, 0x00, 0x00, 0x00],
        );
        assert_packet_bytes_round_trip(
            &Packet::Publish(Publish::new("a", QoS::AtMostOnce, Bytes::new(), None)),
            &[0x30, 0x04, 0x00, 0x01, b'a', 0x00],
        );

        let mut puback = PubAck::new(1, None);
        puback.reason = PubAckReason::NoMatchingSubscribers;
        assert_packet_bytes_round_trip(
            &Packet::PubAck(puback),
            &[0x40, 0x04, 0x00, 0x01, 0x10, 0x00],
        );

        let mut pubrec = PubRec::new(1, None);
        pubrec.reason = PubRecReason::NoMatchingSubscribers;
        assert_packet_bytes_round_trip(
            &Packet::PubRec(pubrec),
            &[0x50, 0x04, 0x00, 0x01, 0x10, 0x00],
        );

        let mut release = PubRel::new(1, None);
        release.reason = PubRelReason::PacketIdentifierNotFound;
        assert_packet_bytes_round_trip(
            &Packet::PubRel(release),
            &[0x62, 0x04, 0x00, 0x01, 0x92, 0x00],
        );

        let mut pubcomp = PubComp::new(1, None);
        pubcomp.reason = PubCompReason::PacketIdentifierNotFound;
        assert_packet_bytes_round_trip(
            &Packet::PubComp(pubcomp),
            &[0x70, 0x04, 0x00, 0x01, 0x92, 0x00],
        );

        assert_packet_bytes_round_trip(
            &Packet::Subscribe(Subscribe {
                pkid: 1,
                filters: vec![SubscribeFilter::new("a", QoS::AtMostOnce)],
                properties: None,
            }),
            &[0x82, 0x07, 0x00, 0x01, 0x00, 0x00, 0x01, b'a', 0x00],
        );
        assert_packet_bytes_round_trip(
            &Packet::SubAck(SubAck {
                pkid: 1,
                return_codes: vec![SubscribeReasonCode::Success(QoS::AtMostOnce)],
                properties: None,
            }),
            &[0x90, 0x04, 0x00, 0x01, 0x00, 0x00],
        );
        assert_packet_bytes_round_trip(
            &Packet::Unsubscribe(Unsubscribe {
                pkid: 1,
                ..Unsubscribe::new("a", None)
            }),
            &[0xA2, 0x06, 0x00, 0x01, 0x00, 0x00, 0x01, b'a'],
        );
        assert_packet_bytes_round_trip(
            &Packet::UnsubAck(UnsubAck {
                pkid: 1,
                reasons: vec![UnsubAckReason::Success],
                properties: None,
            }),
            &[0xB0, 0x04, 0x00, 0x01, 0x00, 0x00],
        );

        let mut disconnect = Disconnect::new(DisconnectReasonCode::UnspecifiedError);
        disconnect.properties = None;
        assert_packet_bytes_round_trip(&Packet::Disconnect(disconnect), &[0xE0, 0x02, 0x80, 0x00]);
        assert_packet_bytes_round_trip(
            &Packet::Auth(Auth::new(AuthReasonCode::Success, None)),
            &[0xF0, 0x00],
        );
    }

    #[test]
    fn non_zero_property_length_is_vbi_encoded_and_excludes_its_own_bytes() {
        let props = ConnectProperties {
            session_expiry_interval: Some(300),
            ..ConnectProperties::new()
        };
        let packet = Packet::Connect(
            Connect {
                keep_alive: 60,
                client_id: "c".into(),
                clean_start: true,
                properties: Some(props),
            },
            None,
            ConnectAuth::None,
        );

        let mut encoded = BytesMut::new();
        packet.write(&mut encoded, None).unwrap();

        // CONNECT byte layout: fixed header (1) + remaining length VBI (1) + protocol name
        // length (2) + "MQTT" (4) + protocol version (1) + connect flags (1) + keep alive (2)
        // = Property Length VBI at offset 12.
        let prop_len_offset = 12;
        assert_eq!(
            encoded[prop_len_offset], 5,
            "Property Length VBI should be 5"
        );

        let prop_data_start = prop_len_offset + 1;
        assert_eq!(
            encoded[prop_data_start], 0x11,
            "first property byte should be SessionExpiryInterval identifier (0x11)"
        );

        let expected: &[u8] = &[
            0x10, 0x13, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x05, 0x02, 0x00, 0x3C, 0x05, 0x11,
            0x00, 0x00, 0x01, 0x2C, 0x00, 0x01, b'c',
        ];
        assert_eq!(&encoded[..], expected);

        let decoded = Packet::read(&mut encoded, None).unwrap();
        assert_eq!(
            decoded,
            Packet::Connect(
                Connect {
                    keep_alive: 60,
                    client_id: "c".into(),
                    clean_start: true,
                    properties: Some(ConnectProperties {
                        session_expiry_interval: Some(300),
                        ..ConnectProperties::new()
                    }),
                },
                None,
                ConnectAuth::None,
            )
        );
    }

    #[test]
    fn property_length_uses_multi_byte_vbi_when_property_data_exceeds_127_bytes() {
        // Each UserProperty("012345678901234", "012345678901234") contributes
        // 1 + 2 + 15 + 2 + 15 = 35 bytes. Four of them total 140 bytes.
        // Add session_expiry_interval (1 + 4 = 5) and receive_maximum (1 + 2 = 3)
        // for a grand total of 140 + 5 + 3 = 148 bytes of property data.
        // 148 >= 128 requires a 2-byte VBI: (148 & 0x7F) | 0x80 = 0x94, 148 >> 7 = 0x01.
        let k = "012345678901234";
        let v = "012345678901234";
        let props = ConnectProperties {
            session_expiry_interval: Some(300),
            receive_maximum: Some(20),
            user_properties: vec![
                (k.to_owned(), v.to_owned()),
                (k.to_owned(), v.to_owned()),
                (k.to_owned(), v.to_owned()),
                (k.to_owned(), v.to_owned()),
            ],
            ..ConnectProperties::new()
        };
        let packet = Packet::Connect(
            Connect {
                keep_alive: 60,
                client_id: "c".into(),
                clean_start: true,
                properties: Some(props),
            },
            None,
            ConnectAuth::None,
        );

        let mut encoded = BytesMut::new();
        packet.write(&mut encoded, None).unwrap();

        // Remaining length is 163, which needs 2-byte VBI encoding.
        // CONNECT byte layout: fixed header (1) + remaining length VBI (2) + protocol name
        // length (2) + "MQTT" (4) + protocol version (1) + connect flags (1) + keep alive (2)
        // = Property Length VBI at offset 13.
        let prop_len_offset = 13;
        let vbi_byte_0 = encoded[prop_len_offset] as usize;
        let vbi_byte_1 = encoded[prop_len_offset + 1] as usize;
        assert_ne!(
            vbi_byte_0 & 0x80,
            0,
            "first VBI byte should have continuation bit set for property data >= 128"
        );
        let decoded_prop_len = (vbi_byte_0 & 0x7F) | ((vbi_byte_1 & 0x7F) << 7);
        assert_eq!(decoded_prop_len, 148, "Property Length should be 148");

        let vbi_len = 2;
        let prop_data_start = prop_len_offset + vbi_len;
        assert_eq!(
            encoded[prop_data_start], 0x11,
            "first property byte should be SessionExpiryInterval identifier (0x11)"
        );

        let expected: &[u8] = &[
            // fixed header + remaining length VBI (163 = [0xA3, 0x01])
            0x10, 0xA3, 0x01, // protocol name: length + "MQTT"
            0x00, 0x04, b'M', b'Q', b'T', b'T',
            // protocol version + connect flags + keep alive
            0x05, 0x02, 0x00, 0x3C, // Property Length VBI (148 = 0x94, 0x01)
            0x94, 0x01, // SessionExpiryInterval: id(0x11) + u32(300 = 0x0000012C)
            0x11, 0x00, 0x00, 0x01, 0x2C, // ReceiveMaximum: id(0x21) + u16(20 = 0x0014)
            0x21, 0x00, 0x14, // UserProperty 1: id(0x26) + key + value
            0x26, 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0',
            b'1', b'2', b'3', b'4', 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7',
            b'8', b'9', b'0', b'1', b'2', b'3', b'4', // UserProperty 2
            0x26, 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0',
            b'1', b'2', b'3', b'4', 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7',
            b'8', b'9', b'0', b'1', b'2', b'3', b'4', // UserProperty 3
            0x26, 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0',
            b'1', b'2', b'3', b'4', 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7',
            b'8', b'9', b'0', b'1', b'2', b'3', b'4', // UserProperty 4
            0x26, 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0',
            b'1', b'2', b'3', b'4', 0x00, 0x0F, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7',
            b'8', b'9', b'0', b'1', b'2', b'3', b'4', // client ID: length + "c"
            0x00, 0x01, b'c',
        ];
        assert_eq!(&encoded[..], expected);

        let decoded = Packet::read(&mut encoded, None).unwrap();
        assert_eq!(
            decoded,
            Packet::Connect(
                Connect {
                    keep_alive: 60,
                    client_id: "c".into(),
                    clean_start: true,
                    properties: Some(ConnectProperties {
                        session_expiry_interval: Some(300),
                        receive_maximum: Some(20),
                        user_properties: vec![
                            (k.to_owned(), v.to_owned()),
                            (k.to_owned(), v.to_owned()),
                            (k.to_owned(), v.to_owned()),
                            (k.to_owned(), v.to_owned()),
                        ],
                        ..ConnectProperties::new()
                    }),
                },
                None,
                ConnectAuth::None,
            )
        );
    }

    #[test]
    fn check_rejects_oversized_packet_on_partial_frame() {
        let stream = [0x30, 0x14];
        let result = super::check(stream.iter(), Some(10));

        assert!(matches!(
            result,
            Err(Error::PayloadSizeLimitExceeded {
                pkt_size: 22,
                max: 10,
            })
        ));
    }

    #[test]
    fn check_rejects_when_total_packet_size_exceeds_limit() {
        let stream = [0x30, 0x09];
        let result = super::check(stream.iter(), Some(10));

        assert!(matches!(
            result,
            Err(Error::PayloadSizeLimitExceeded {
                pkt_size: 11,
                max: 10,
            })
        ));
    }

    // MQTT-3.1.2-24: a packet whose total size equals the Maximum Packet Size
    // (fixed-header bytes included) is legal. The limit is exclusive, so the
    // exact boundary MUST be accepted to avoid silently dropping valid frames.
    #[test]
    fn check_accepts_packet_exactly_at_limit() {
        // PUBLISH QoS0: fixed header 0x30 + remaining length 0x08 = total size 10.
        let stream = [0x30, 0x08, 0x00, 0x01, b'a', 0x00, 0x42, 0x00, 0x00, 0x00];
        let result = super::check(stream.iter(), Some(10));

        assert!(result.is_ok());
        assert_eq!(result.unwrap().frame_length(), 10);
    }

    // MQTT-2.1.3-1: Reserved flag bits MUST be set to the required value.
    // For most packet types the lower 4 bits of byte 1 must be 0.
    // SUBSCRIBE, UNSUBSCRIBE, and PUBREL require flags == 0b0010.
    // PUBLISH uses the flag bits for DUP/QoS/RETAIN, so any value is valid.

    #[test]
    fn read_rejects_connect_with_nonzero_reserved_flags() {
        // CONNECT is type 1 (0x10), flags must be 0. 0x11 has flags=1.
        let mut stream = BytesMut::from(&[0x11, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_connack_with_nonzero_reserved_flags() {
        // CONNACK is type 2 (0x20), flags must be 0. 0x2F has flags=0xF.
        let mut stream = BytesMut::from(&[0x2F, 0x03, 0x00, 0x00, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_puback_with_nonzero_reserved_flags() {
        // PUBACK is type 4 (0x40), flags must be 0. 0x41 has flags=1.
        let mut stream = BytesMut::from(&[0x41, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_pubrec_with_nonzero_reserved_flags() {
        // PUBREC is type 5 (0x50), flags must be 0. 0x51 has flags=1.
        let mut stream = BytesMut::from(&[0x51, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_pubrel_with_wrong_reserved_flags() {
        // PUBREL is type 6 (0x62), flags must be 0b0010. 0x60 has flags=0.
        let mut stream = BytesMut::from(&[0x60, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_pubcomp_with_nonzero_reserved_flags() {
        // PUBCOMP is type 7 (0x70), flags must be 0. 0x71 has flags=1.
        let mut stream = BytesMut::from(&[0x71, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_subscribe_with_wrong_reserved_flags() {
        // SUBSCRIBE is type 8 (0x82), flags must be 0b0010. 0x80 has flags=0.
        let mut stream = BytesMut::from(&[0x80, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_suback_with_nonzero_reserved_flags() {
        // SUBACK is type 9 (0x90), flags must be 0. 0x91 has flags=1.
        let mut stream = BytesMut::from(&[0x91, 0x03, 0x00, 0x01, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_unsubscribe_with_wrong_reserved_flags() {
        // UNSUBSCRIBE is type 10 (0xA2), flags must be 0b0010. 0xA0 has flags=0.
        let mut stream = BytesMut::from(&[0xA0, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_unsuback_with_nonzero_reserved_flags() {
        // UNSUBACK is type 11 (0xB0), flags must be 0. 0xB1 has flags=1.
        let mut stream = BytesMut::from(&[0xB1, 0x03, 0x00, 0x01, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_pingreq_with_nonzero_reserved_flags() {
        // PINGREQ is type 12 (0xC0), flags must be 0. 0xC1 has flags=1.
        let mut stream = BytesMut::from(&[0xC1, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_pingresp_with_nonzero_reserved_flags() {
        // PINGRESP is type 13 (0xD0), flags must be 0. 0xD1 has flags=1.
        let mut stream = BytesMut::from(&[0xD1, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_disconnect_with_nonzero_reserved_flags() {
        // DISCONNECT is type 14 (0xE0), flags must be 0. 0xE1 has flags=1.
        let mut stream = BytesMut::from(&[0xE1, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_rejects_auth_with_nonzero_reserved_flags() {
        // AUTH is type 15 (0xF0), flags must be 0. 0xF1 has flags=1.
        let mut stream = BytesMut::from(&[0xF1, 0x00][..]);
        let result = Packet::read(&mut stream, Some(1024));
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
    }

    #[test]
    fn read_accepts_publish_with_any_flag_combination() {
        // PUBLISH uses flag bits for DUP/QoS/RETAIN, so all combinations are valid
        // at the fixed-header level. Only QoS 3 is rejected later by Publish::read.
        // 0x3F = PUBLISH with all flag bits set (QoS 3, DUP=1, RETAIN=1).
        // This should pass flag validation but fail in Publish::read with MalformedPacket.
        let mut stream = BytesMut::from(&[0x3F, 0x02, 0x00, 0x01][..]);
        let result = Packet::read(&mut stream, Some(1024));
        // Flag validation passes; Publish::read rejects QoS 3
        assert!(matches!(result, Err(Error::MalformedPacket)));
    }

    #[test]
    fn validate_flags_const_fn_works_for_all_types() {
        // Smoke test that the const fn compiles and returns correct results
        assert!(validate_fixed_header_flags(PacketType::Publish, 0x3F).is_ok());
        assert!(validate_fixed_header_flags(PacketType::PubRel, 0x62).is_ok());
        assert!(validate_fixed_header_flags(PacketType::Subscribe, 0x82).is_ok());
        assert!(validate_fixed_header_flags(PacketType::Unsubscribe, 0xA2).is_ok());
        assert!(validate_fixed_header_flags(PacketType::Connect, 0x10).is_ok());
        assert!(validate_fixed_header_flags(PacketType::ConnAck, 0x20).is_ok());
        assert!(validate_fixed_header_flags(PacketType::Disconnect, 0xE0).is_ok());
        assert!(validate_fixed_header_flags(PacketType::Auth, 0xF0).is_ok());

        assert!(validate_fixed_header_flags(PacketType::PubRel, 0x60).is_err());
        assert!(validate_fixed_header_flags(PacketType::Subscribe, 0x80).is_err());
        assert!(validate_fixed_header_flags(PacketType::ConnAck, 0x2F).is_err());
        assert!(validate_fixed_header_flags(PacketType::Disconnect, 0xE1).is_err());
    }
}
