//! Allocator-free MQTT 3.1.1 packet views.
//!
//! [`inspect`] and [`decode`] accept a receive slice containing one complete
//! frame followed by optional additional bytes. They never consume or mutate
//! it; successful decode returns the first validated frame and the exact
//! remainder. Incomplete input is reported separately with the additional byte
//! count when the fixed header makes it knowable. Variable fields borrow the
//! frame. Repeated-field views are validated completely before `decode`
//! succeeds and expose infallible, cloneable, restartable, wire-order
//! iterators; each traversal is linear in that field's encoded size.
//!
//! [`PacketRef::encoded_len`] validates constructed packets with checked MQTT
//! length arithmetic. [`PacketRef::encode`] performs that preflight before
//! touching its caller-provided slice, so validation and capacity failures are
//! transactional. The maximum MQTT Remaining Length is 268,435,455 bytes.

use core::slice;

use mqttbytes_core::cursor::{WireWrite, write_fixed_header};
use mqttbytes_core::primitives::{MAX_REMAINING_LENGTH, len_len};
use mqttbytes_core::{QoS, ReadCursor, WriteCursor, checked_add, valid_filter, valid_topic};

use crate::{Error, FixedHeader, PacketType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    pub fixed_header: FixedHeader,
    pub frame_len: usize,
}

/// Determines the extent of the first frame and checks its fixed header.
///
/// # Errors
///
/// Returns an error for incomplete input, an invalid fixed header, or an exceeded size limit.
pub fn inspect(input: &[u8], max_size: usize) -> Result<FrameInfo, Error> {
    let fixed_header = crate::check(input.iter(), max_size)?;
    Ok(FrameInfo {
        frame_len: fixed_header.frame_length(),
        fixed_header,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectReturnCodeRef {
    Success,
    RefusedProtocolVersion,
    BadClientId,
    ServiceUnavailable,
    BadUserNamePassword,
    NotAuthorized,
}

impl ConnectReturnCodeRef {
    pub(crate) const fn from_u8(value: u8) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Success),
            1 => Ok(Self::RefusedProtocolVersion),
            2 => Ok(Self::BadClientId),
            3 => Ok(Self::ServiceUnavailable),
            4 => Ok(Self::BadUserNamePassword),
            5 => Ok(Self::NotAuthorized),
            value => Err(Error::InvalidConnectReturnCode(value)),
        }
    }
    const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastWillRef<'a> {
    pub topic: &'a str,
    pub message: &'a [u8],
    pub qos: QoS,
    pub retain: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectAuthRef<'a> {
    #[default]
    None,
    Username {
        username: &'a str,
    },
    UsernamePassword {
        username: &'a str,
        password: &'a [u8],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectRef<'a> {
    pub keep_alive: u16,
    pub client_id: &'a str,
    pub clean_session: bool,
    pub last_will: Option<LastWillRef<'a>>,
    pub auth: ConnectAuthRef<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnAckRef {
    pub session_present: bool,
    pub code: ConnectReturnCodeRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishRef<'a> {
    pub dup: bool,
    pub qos: QoS,
    pub retain: bool,
    pub topic: &'a str,
    pub pkid: Option<u16>,
    pub payload: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketIdRef {
    pub pkid: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribeFilterRef<'a> {
    pub path: &'a str,
    pub qos: QoS,
}

#[derive(Debug, Clone, Copy)]
enum FiltersBacking<'a> {
    Wire(&'a [u8]),
    Slice(&'a [SubscribeFilterRef<'a>]),
}

#[derive(Debug, Clone, Copy)]
pub struct SubscribeFiltersRef<'a>(FiltersBacking<'a>);

impl<'a> SubscribeFiltersRef<'a> {
    #[must_use]
    pub const fn from_slice(value: &'a [SubscribeFilterRef<'a>]) -> Self {
        Self(FiltersBacking::Slice(value))
    }
    #[must_use]
    pub fn iter(&self) -> SubscribeFiltersIter<'a> {
        SubscribeFiltersIter(match self.0 {
            FiltersBacking::Wire(v) => SubscribeFiltersIterInner::Wire(ReadCursor::new(v)),
            FiltersBacking::Slice(v) => SubscribeFiltersIterInner::Slice(v.iter()),
        })
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }
}

impl<'a> IntoIterator for &SubscribeFiltersRef<'a> {
    type Item = SubscribeFilterRef<'a>;
    type IntoIter = SubscribeFiltersIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Debug, Clone)]
pub struct SubscribeFiltersIter<'a>(SubscribeFiltersIterInner<'a>);

#[derive(Debug, Clone)]
enum SubscribeFiltersIterInner<'a> {
    Wire(ReadCursor<'a>),
    Slice(slice::Iter<'a, SubscribeFilterRef<'a>>),
}

impl<'a> Iterator for SubscribeFiltersIter<'a> {
    type Item = SubscribeFilterRef<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            SubscribeFiltersIterInner::Slice(iter) => iter.next().copied(),
            SubscribeFiltersIterInner::Wire(cursor) if cursor.remaining() == 0 => None,
            SubscribeFiltersIterInner::Wire(cursor) => {
                let path = cursor.read_mqtt_str().ok()?;
                let qos = qos(cursor.read_u8().ok()?).ok()?;
                Some(SubscribeFilterRef { path, qos })
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SubscribeRef<'a> {
    pub pkid: u16,
    pub filters: SubscribeFiltersRef<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeReasonCodeRef {
    Success(QoS),
    Failure,
}

#[derive(Debug, Clone, Copy)]
enum ReasonsBacking<'a> {
    Wire(&'a [u8]),
    Slice(&'a [SubscribeReasonCodeRef]),
}

#[derive(Debug, Clone, Copy)]
pub struct SubscribeReasonsRef<'a>(ReasonsBacking<'a>);
impl<'a> SubscribeReasonsRef<'a> {
    const fn len(&self) -> usize {
        match self.0 {
            ReasonsBacking::Wire(values) => values.len(),
            ReasonsBacking::Slice(values) => values.len(),
        }
    }

    #[must_use]
    pub const fn from_slice(value: &'a [SubscribeReasonCodeRef]) -> Self {
        Self(ReasonsBacking::Slice(value))
    }
    #[must_use]
    pub fn iter(&self) -> SubscribeReasonsIter<'a> {
        SubscribeReasonsIter(match self.0 {
            ReasonsBacking::Wire(v) => SubscribeReasonsIterInner::Wire(v.iter()),
            ReasonsBacking::Slice(v) => SubscribeReasonsIterInner::Slice(v.iter()),
        })
    }
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'a> IntoIterator for &SubscribeReasonsRef<'a> {
    type Item = SubscribeReasonCodeRef;
    type IntoIter = SubscribeReasonsIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
#[derive(Debug, Clone)]
pub struct SubscribeReasonsIter<'a>(SubscribeReasonsIterInner<'a>);

#[derive(Debug, Clone)]
enum SubscribeReasonsIterInner<'a> {
    Wire(slice::Iter<'a, u8>),
    Slice(slice::Iter<'a, SubscribeReasonCodeRef>),
}
impl Iterator for SubscribeReasonsIter<'_> {
    type Item = SubscribeReasonCodeRef;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            SubscribeReasonsIterInner::Slice(v) => v.next().copied(),
            SubscribeReasonsIterInner::Wire(v) => suback_reason(*v.next()?).ok(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SubAckRef<'a> {
    pub pkid: u16,
    pub return_codes: SubscribeReasonsRef<'a>,
}

#[derive(Debug, Clone, Copy)]
enum TopicsBacking<'a> {
    Wire(&'a [u8]),
    Slice(&'a [&'a str]),
}
#[derive(Debug, Clone, Copy)]
pub struct TopicFiltersRef<'a>(TopicsBacking<'a>);
impl<'a> TopicFiltersRef<'a> {
    #[must_use]
    pub const fn from_slice(value: &'a [&'a str]) -> Self {
        Self(TopicsBacking::Slice(value))
    }
    #[must_use]
    pub fn iter(&self) -> TopicFiltersIter<'a> {
        TopicFiltersIter(match self.0 {
            TopicsBacking::Wire(v) => TopicFiltersIterInner::Wire(ReadCursor::new(v)),
            TopicsBacking::Slice(v) => TopicFiltersIterInner::Slice(v.iter()),
        })
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }
}

impl<'a> IntoIterator for &TopicFiltersRef<'a> {
    type Item = &'a str;
    type IntoIter = TopicFiltersIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
#[derive(Debug, Clone)]
pub struct TopicFiltersIter<'a>(TopicFiltersIterInner<'a>);

#[derive(Debug, Clone)]
enum TopicFiltersIterInner<'a> {
    Wire(ReadCursor<'a>),
    Slice(slice::Iter<'a, &'a str>),
}
impl<'a> Iterator for TopicFiltersIter<'a> {
    type Item = &'a str;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            TopicFiltersIterInner::Slice(v) => v.next().copied(),
            TopicFiltersIterInner::Wire(v) if v.remaining() == 0 => None,
            TopicFiltersIterInner::Wire(v) => v.read_mqtt_str().ok(),
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub struct UnsubscribeRef<'a> {
    pub pkid: u16,
    pub topics: TopicFiltersRef<'a>,
}

#[derive(Debug, Clone, Copy)]
pub enum PacketRef<'a> {
    Connect(ConnectRef<'a>),
    ConnAck(ConnAckRef),
    Publish(PublishRef<'a>),
    PubAck(PacketIdRef),
    PubRec(PacketIdRef),
    PubRel(PacketIdRef),
    PubComp(PacketIdRef),
    Subscribe(SubscribeRef<'a>),
    SubAck(SubAckRef<'a>),
    Unsubscribe(UnsubscribeRef<'a>),
    UnsubAck(PacketIdRef),
    PingReq,
    PingResp,
    Disconnect,
}

/// Validates and decodes the first frame, returning the remaining input.
///
/// # Errors
///
/// Returns an error for incomplete input, an invalid packet, or an exceeded size limit.
pub fn decode(input: &[u8], max_size: usize) -> Result<(PacketRef<'_>, &[u8]), Error> {
    let info = inspect(input, max_size)?;
    let frame = &input[..info.frame_len];
    let remainder = &input[info.frame_len..];
    Ok((decode_frame(frame, info.fixed_header)?, remainder))
}

pub(crate) fn decode_frame(
    input: &[u8],
    fixed_header: FixedHeader,
) -> Result<PacketRef<'_>, Error> {
    let frame = input;
    let packet_type = fixed_header.packet_type()?;
    let mut cursor = ReadCursor::new(&frame[fixed_header.header_len..]);
    let packet = match packet_type {
        PacketType::Connect => PacketRef::Connect(decode_connect(&mut cursor)?),
        PacketType::ConnAck => {
            let flags = cursor.read_u8()?;
            let code = ConnectReturnCodeRef::from_u8(cursor.read_u8()?)?;
            if flags & 0xfe != 0 || (flags & 1 != 0 && code != ConnectReturnCodeRef::Success) {
                return Err(Error::IncorrectPacketFormat);
            }
            PacketRef::ConnAck(ConnAckRef {
                session_present: flags & 1 != 0,
                code,
            })
        }
        PacketType::Publish => PacketRef::Publish(decode_publish(frame[0], &mut cursor)?),
        PacketType::Subscribe => {
            let pkid = packet_id(&mut cursor)?;
            let bytes = cursor.rest();
            visit_filters(bytes, |_| ())?;
            PacketRef::Subscribe(SubscribeRef {
                pkid,
                filters: SubscribeFiltersRef(FiltersBacking::Wire(bytes)),
            })
        }
        PacketType::SubAck => {
            let (pkid, bytes) = read_suback(&mut cursor)?;
            if bytes.is_empty() {
                return Err(Error::PayloadRequired);
            }
            for value in bytes {
                suback_reason(*value)?;
            }
            PacketRef::SubAck(SubAckRef {
                pkid,
                return_codes: SubscribeReasonsRef(ReasonsBacking::Wire(bytes)),
            })
        }
        PacketType::Unsubscribe => PacketRef::Unsubscribe(decode_unsubscribe(&mut cursor, |_| {})?),
        PacketType::PubAck
        | PacketType::PubRec
        | PacketType::PubRel
        | PacketType::PubComp
        | PacketType::UnsubAck => {
            let value = PacketIdRef {
                pkid: packet_id(&mut cursor)?,
            };
            match packet_type {
                PacketType::PubAck => PacketRef::PubAck(value),
                PacketType::PubRec => PacketRef::PubRec(value),
                PacketType::PubRel => PacketRef::PubRel(value),
                PacketType::PubComp => PacketRef::PubComp(value),
                _ => PacketRef::UnsubAck(value),
            }
        }
        PacketType::PingReq | PacketType::PingResp | PacketType::Disconnect => match packet_type {
            PacketType::PingReq => PacketRef::PingReq,
            PacketType::PingResp => PacketRef::PingResp,
            _ => PacketRef::Disconnect,
        },
    };
    Ok(packet)
}

fn decode_connect<'a>(cursor: &mut ReadCursor<'a>) -> Result<ConnectRef<'a>, Error> {
    if cursor.read_mqtt_str()? != "MQTT" {
        return Err(Error::InvalidProtocol);
    }
    let level = cursor.read_u8()?;
    if level != 4 {
        return Err(Error::InvalidProtocolLevel(level));
    }
    let flags = cursor.read_u8()?;
    validate_connect_flags(flags)?;
    let keep_alive = cursor.read_u16()?;
    let client_id = cursor.read_mqtt_str()?;
    let clean_session = flags & 2 != 0;
    let last_will = if flags & 4 != 0 {
        let topic = cursor.read_mqtt_str()?;
        if topic.is_empty() || !valid_topic(topic) {
            return Err(Error::IncorrectPacketFormat);
        }
        let message = cursor.read_mqtt_bytes()?;
        Some(LastWillRef {
            topic,
            message,
            qos: qos((flags >> 3) & 3)?,
            retain: flags & 0x20 != 0,
        })
    } else {
        None
    };
    let auth = match (flags & 0x80 != 0, flags & 0x40 != 0) {
        (false, false) => ConnectAuthRef::None,
        (true, false) => ConnectAuthRef::Username {
            username: cursor.read_mqtt_str()?,
        },
        (true, true) => ConnectAuthRef::UsernamePassword {
            username: cursor.read_mqtt_str()?,
            password: cursor.read_mqtt_bytes()?,
        },
        (false, true) => return Err(Error::IncorrectPacketFormat),
    };
    if cursor.remaining() != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    if client_id.is_empty() && !clean_session {
        return Err(Error::ClientIdentifierRejected);
    }
    Ok(ConnectRef {
        keep_alive,
        client_id,
        clean_session,
        last_will,
        auth,
    })
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn decode_publish_frame(
    frame: &[u8],
    header: FixedHeader,
) -> Result<PublishRef<'_>, Error> {
    decode_publish(
        header.byte1,
        &mut ReadCursor::new(&frame[header.header_len..]),
    )
}

#[inline]
fn decode_publish<'a>(byte1: u8, cursor: &mut ReadCursor<'a>) -> Result<PublishRef<'a>, Error> {
    let qos = qos((byte1 >> 1) & 3)?;

    let topic = core::str::from_utf8(cursor.read_mqtt_bytes()?)
        .map_err(|source| Error::TopicNotUtf8 { source })?;
    validate_publish_topic(topic)?;
    let pkid = if qos == QoS::AtMostOnce {
        None
    } else {
        Some(packet_id(cursor)?)
    };
    let payload = cursor.rest();
    Ok(PublishRef {
        dup: byte1 & 8 != 0,
        qos,
        retain: byte1 & 1 != 0,
        topic,
        pkid,
        payload,
    })
}

fn visit_filters<'a>(
    bytes: &'a [u8],
    mut visit: impl FnMut(SubscribeFilterRef<'a>),
) -> Result<(), Error> {
    if bytes.is_empty() {
        return Err(Error::EmptySubscription);
    }
    let mut cursor = ReadCursor::new(bytes);
    while cursor.remaining() != 0 {
        let path = read_filter(&mut cursor)?;
        let options = cursor.read_u8()?;
        if options & 0xfc != 0 {
            return Err(Error::IncorrectPacketFormat);
        }
        visit(SubscribeFilterRef {
            path,
            qos: qos(options)?,
        });
    }
    Ok(())
}

#[cfg(feature = "alloc")]
pub(crate) fn visit_subscribe_frame<'a>(
    frame: &'a [u8],
    header: FixedHeader,
    visit: impl FnMut(SubscribeFilterRef<'a>),
) -> Result<u16, Error> {
    let mut cursor = ReadCursor::new(&frame[header.header_len..]);
    let pkid = packet_id(&mut cursor)?;
    visit_filters(cursor.rest(), visit)?;
    Ok(pkid)
}

pub(crate) fn decode_unsubscribe<'a>(
    cursor: &mut ReadCursor<'a>,
    mut visit: impl FnMut(&'a str),
) -> Result<UnsubscribeRef<'a>, Error> {
    let pkid = packet_id(cursor)?;
    let bytes = cursor.rest();
    if bytes.is_empty() {
        return Err(Error::EmptyUnsubscription);
    }
    while cursor.remaining() != 0 {
        visit(read_filter(cursor)?);
    }
    Ok(UnsubscribeRef {
        pkid,
        topics: TopicFiltersRef(TopicsBacking::Wire(bytes)),
    })
}

fn read_filter<'a>(cursor: &mut ReadCursor<'a>) -> Result<&'a str, Error> {
    let filter = core::str::from_utf8(cursor.read_mqtt_bytes()?)
        .map_err(|source| Error::TopicNotUtf8 { source })?;
    if !valid_filter(filter) {
        return Err(invalid_filter(filter));
    }
    Ok(filter)
}

#[inline]
pub(crate) fn read_suback<'a>(cursor: &mut ReadCursor<'a>) -> Result<(u16, &'a [u8]), Error> {
    let pkid = packet_id(cursor)?;
    Ok((pkid, cursor.rest()))
}

#[inline]
pub(crate) fn packet_id(cursor: &mut ReadCursor<'_>) -> Result<u16, Error> {
    let value = cursor.read_u16()?;
    if value == 0 {
        Err(Error::PacketIdZero)
    } else {
        Ok(value)
    }
}
fn qos(value: u8) -> Result<QoS, Error> {
    mqttbytes_core::qos(value).ok_or(Error::InvalidQoS(value))
}
pub(crate) const fn suback_reason(value: u8) -> Result<SubscribeReasonCodeRef, Error> {
    match value {
        0 => Ok(SubscribeReasonCodeRef::Success(QoS::AtMostOnce)),
        1 => Ok(SubscribeReasonCodeRef::Success(QoS::AtLeastOnce)),
        2 => Ok(SubscribeReasonCodeRef::Success(QoS::ExactlyOnce)),
        0x80 => Ok(SubscribeReasonCodeRef::Failure),
        v => Err(Error::InvalidSubscribeReasonCode(v)),
    }
}
const fn validate_connect_flags(flags: u8) -> Result<(), Error> {
    if flags & 1 != 0
        || (flags & 4 == 0 && flags & 0x38 != 0)
        || (flags & 0x40 != 0 && flags & 0x80 == 0)
    {
        Err(Error::IncorrectPacketFormat)
    } else {
        Ok(())
    }
}
pub(crate) const fn validate_flags(packet: PacketType, byte1: u8) -> Result<(), Error> {
    let flags = byte1 & 15;
    let valid = match packet {
        PacketType::Publish => true,
        PacketType::PubRel | PacketType::Subscribe | PacketType::Unsubscribe => flags == 2,
        _ => flags == 0,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::IncorrectPacketFormat)
    }
}

fn invalid_filter(filter: &str) -> Error {
    if filter.as_bytes().contains(&0) {
        Error::MalformedPacket
    } else {
        Error::IncorrectPacketFormat
    }
}

#[inline]
fn string_len(value: &str) -> Result<usize, Error> {
    if value.as_bytes().contains(&0) {
        return Err(Error::MalformedPacket);
    }
    bytes_len(value.as_bytes())
}
#[inline]
fn bytes_len(value: &[u8]) -> Result<usize, Error> {
    if value.len() > usize::from(u16::MAX) {
        Err(Error::PayloadTooLong)
    } else {
        Ok(2 + value.len())
    }
}
#[inline]
fn add(a: usize, b: usize) -> Result<usize, Error> {
    checked_add(a, b).map_err(Error::from)
}

impl PacketRef<'_> {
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

    fn remaining_len(&self) -> Result<usize, Error> {
        Ok(match self {
            Self::Connect(v) => connect_len(v)?,
            Self::ConnAck(v) => {
                if v.session_present && v.code != ConnectReturnCodeRef::Success {
                    return Err(Error::IncorrectPacketFormat);
                }
                2
            }
            Self::Publish(v) => publish_len(v)?,
            Self::PubAck(v)
            | Self::PubRec(v)
            | Self::PubRel(v)
            | Self::PubComp(v)
            | Self::UnsubAck(v) => {
                if v.pkid == 0 {
                    return Err(Error::PacketIdZero);
                }
                2
            }
            Self::Subscribe(v) => subscribe_len(v.pkid, v.filters.iter())?,
            Self::SubAck(v) => suback_len(v.pkid, v.return_codes.len())?,
            Self::Unsubscribe(v) => unsubscribe_len(v.pkid, v.topics.iter())?,
            Self::PingReq | Self::PingResp | Self::Disconnect => 0,
        })
    }

    /// Returns the exact encoded size, including the fixed header.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet violates a wire rule or length limit.
    pub fn encoded_len(&self) -> Result<usize, Error> {
        frame_len(self.remaining_len()?)
    }

    /// Encodes into the prefix of the destination slice.
    ///
    /// # Errors
    ///
    /// Returns an error without changing the destination if preflight fails or the slice is too short.
    pub fn encode(&self, output: &mut [u8]) -> Result<usize, Error> {
        let remaining = self.remaining_len()?;
        let required = frame_len(remaining)?;
        if output.len() < required {
            return Err(Error::InsufficientCapacity {
                required,
                available: output.len(),
            });
        }
        let mut writer = WriteCursor::new(&mut output[..required]);
        self.write_frame(remaining, &mut writer)?;
        debug_assert_eq!(writer.position(), required);
        Ok(required)
    }

    fn write_frame(&self, remaining: usize, w: &mut impl WireWrite) -> Result<(), Error> {
        let byte1 = match self {
            Self::Connect(_) => 0x10,
            Self::ConnAck(_) => 0x20,
            Self::Publish(v) => publish_byte(v),
            Self::PubAck(_) => 0x40,
            Self::PubRec(_) => 0x50,
            Self::PubRel(_) => 0x62,
            Self::PubComp(_) => 0x70,
            Self::Subscribe(_) => 0x82,
            Self::SubAck(_) => 0x90,
            Self::Unsubscribe(_) => 0xa2,
            Self::UnsubAck(_) => 0xb0,
            Self::PingReq => 0xc0,
            Self::PingResp => 0xd0,
            Self::Disconnect => 0xe0,
        };
        write_fixed_header(w, byte1, remaining)?;
        match self {
            Self::Connect(v) => write_connect(v, w)?,
            Self::ConnAck(v) => {
                w.write_u8(u8::from(v.session_present))?;
                w.write_u8(v.code.as_u8())?;
            }
            Self::Publish(v) => write_publish(v, w)?,
            Self::PubAck(v)
            | Self::PubRec(v)
            | Self::PubRel(v)
            | Self::PubComp(v)
            | Self::UnsubAck(v) => w.write_u16(v.pkid)?,
            Self::Subscribe(v) => write_subscribe(v.pkid, v.filters.iter(), w)?,
            Self::SubAck(v) => {
                w.write_u16(v.pkid)?;
                match v.return_codes.0 {
                    ReasonsBacking::Wire(codes) => w.write_slice(codes)?,
                    ReasonsBacking::Slice(codes) => {
                        for code in codes {
                            w.write_u8(match code {
                                SubscribeReasonCodeRef::Success(q) => *q as u8,
                                SubscribeReasonCodeRef::Failure => 0x80,
                            })?;
                        }
                    }
                }
            }
            Self::Unsubscribe(v) => write_unsubscribe(v.pkid, v.topics.iter(), w)?,
            Self::PingReq | Self::PingResp | Self::Disconnect => {}
        }
        Ok(())
    }

    #[cfg(feature = "alloc")]
    pub(crate) fn write_owned(
        &self,
        output: &mut bytes::BytesMut,
        max: usize,
    ) -> Result<usize, Error> {
        let remaining = self.remaining_len()?;
        let size = frame_len(remaining)?;
        if size > max {
            return Err(Error::OutgoingPacketTooLarge {
                pkt_size: size,
                max,
            });
        }
        crate::transactional_write(output, |output| self.write_frame(remaining, output))?;
        Ok(size)
    }

    /// Explicitly allocates and converts this view into the compatibility packet model.
    ///
    /// # Errors
    ///
    /// Returns an error if a manually constructed packet view violates a wire rule or length limit.
    #[cfg(feature = "alloc")]
    pub fn to_owned(self) -> Result<crate::v4::Packet, Error> {
        crate::v4::Packet::try_from(self)
    }
}

#[cfg(feature = "alloc")]
impl TryFrom<PacketRef<'_>> for crate::v4::Packet {
    type Error = Error;

    fn try_from(packet: PacketRef<'_>) -> Result<Self, Self::Error> {
        packet.encoded_len()?;
        Ok(Self::from_borrowed_copy(packet))
    }
}

#[inline]
fn frame_len(remaining: usize) -> Result<usize, Error> {
    if remaining > MAX_REMAINING_LENGTH {
        return Err(Error::PayloadTooLong);
    }
    add(1 + len_len(remaining), remaining)
}

#[inline]
fn subscribe_len<'a>(
    pkid: u16,
    filters: impl Iterator<Item = SubscribeFilterRef<'a>>,
) -> Result<usize, Error> {
    sequence_len(
        pkid,
        filters.map(|filter| {
            if !valid_filter(filter.path) {
                return Err(invalid_filter(filter.path));
            }
            add(bytes_len(filter.path.as_bytes())?, 1)
        }),
        Error::EmptySubscription,
    )
}

#[inline]
fn write_subscribe<'a>(
    pkid: u16,
    filters: impl Iterator<Item = SubscribeFilterRef<'a>>,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    w.write_u16(pkid)?;
    for filter in filters {
        w.write_validated_str(filter.path)?;
        w.write_u8(filter.qos as u8)?;
    }
    Ok(())
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_subscribe(
    pkid: u16,
    filters: &[crate::v4::SubscribeFilter],
    output: &mut bytes::BytesMut,
    max: usize,
) -> Result<usize, Error> {
    let filters = filters.iter().map(|filter| SubscribeFilterRef {
        path: &filter.path,
        qos: filter.qos,
    });
    let remaining = subscribe_len(pkid, filters.clone())?;
    let size = frame_len(remaining)?;
    if size > max {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: size,
            max,
        });
    }
    write_fixed_header(output, 0x82, remaining)?;
    write_subscribe(pkid, filters, output)?;
    Ok(size)
}

fn sequence_len(
    iter_pkid: u16,
    iter: impl Iterator<Item = Result<usize, Error>>,
    empty: Error,
) -> Result<usize, Error> {
    if iter_pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    let mut len = 2;
    let mut any = false;
    for value in iter {
        any = true;
        len = add(len, value?)?;
    }
    if !any {
        return Err(empty);
    }
    Ok(len)
}

#[inline]
fn suback_len(pkid: u16, codes: usize) -> Result<usize, Error> {
    if pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    if codes == 0 {
        return Err(Error::PayloadRequired);
    }
    add(2, codes)
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_suback(
    pkid: u16,
    codes: &[crate::v4::SubscribeReasonCode],
    output: &mut bytes::BytesMut,
    max: usize,
) -> Result<usize, Error> {
    use crate::v4::SubscribeReasonCode;

    let remaining = suback_len(pkid, codes.len())?;
    let size = frame_len(remaining)?;
    if size > max {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: size,
            max,
        });
    }
    let end = add(output.len(), size)?;
    write_fixed_header(output, 0x90, remaining)?;
    output.write_u16(pkid)?;
    let start = output.len();
    output.resize(end, 0);
    for (byte, code) in output[start..].iter_mut().zip(codes) {
        *byte = match code {
            SubscribeReasonCode::Success(qos) => *qos as u8,
            SubscribeReasonCode::Failure => 0x80,
        };
    }
    Ok(size)
}

#[inline]
fn unsubscribe_len<'a>(pkid: u16, filters: impl Iterator<Item = &'a str>) -> Result<usize, Error> {
    sequence_len(
        pkid,
        filters.map(|filter| {
            if !valid_filter(filter) {
                return Err(invalid_filter(filter));
            }
            bytes_len(filter.as_bytes())
        }),
        Error::EmptyUnsubscription,
    )
}

#[inline]
fn write_unsubscribe<'a>(
    pkid: u16,
    filters: impl Iterator<Item = &'a str>,
    output: &mut impl WireWrite,
) -> Result<(), Error> {
    output.write_u16(pkid)?;
    for filter in filters {
        output.write_validated_str(filter)?;
    }
    Ok(())
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_unsubscribe(
    pkid: u16,
    filters: &[alloc::string::String],
    output: &mut bytes::BytesMut,
    max: usize,
) -> Result<usize, Error> {
    let filters = filters.iter().map(alloc::string::String::as_str);
    let remaining = unsubscribe_len(pkid, filters.clone())?;
    let size = frame_len(remaining)?;
    if size > max {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: size,
            max,
        });
    }
    write_fixed_header(output, 0xa2, remaining)?;
    write_unsubscribe(pkid, filters, output)?;
    Ok(size)
}

fn connect_len(v: &ConnectRef<'_>) -> Result<usize, Error> {
    if v.client_id.is_empty() && !v.clean_session {
        return Err(Error::IncorrectPacketFormat);
    }
    let mut len = 10;
    len = add(len, string_len(v.client_id)?)?;
    if let Some(w) = v.last_will {
        if w.topic.is_empty() || !valid_topic(w.topic) {
            return Err(Error::IncorrectPacketFormat);
        }
        len = add(len, string_len(w.topic)?)?;
        len = add(len, bytes_len(w.message)?)?;
    }
    match v.auth {
        ConnectAuthRef::None => {}
        ConnectAuthRef::Username { username } => len = add(len, string_len(username)?)?,
        ConnectAuthRef::UsernamePassword { username, password } => {
            len = add(len, string_len(username)?)?;
            len = add(len, bytes_len(password)?)?;
        }
    }
    Ok(len)
}
#[inline]
fn write_publish(value: &PublishRef<'_>, w: &mut impl WireWrite) -> Result<(), Error> {
    w.write_validated_str(value.topic)?;
    if let Some(pkid) = value.pkid {
        w.write_u16(pkid)?;
    }
    Ok(w.write_slice(value.payload)?)
}

#[inline]
fn publish_byte(v: &PublishRef<'_>) -> u8 {
    0x30 | (u8::from(v.dup) << 3) | ((v.qos as u8) << 1) | u8::from(v.retain)
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_publish(
    value: &PublishRef<'_>,
    output: &mut bytes::BytesMut,
    max: usize,
) -> Result<usize, Error> {
    let remaining = publish_len(value)?;
    let size = frame_len(remaining)?;
    if size > max {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: size,
            max,
        });
    }
    write_fixed_header(output, publish_byte(value), remaining)?;
    write_publish(value, output)?;
    Ok(size)
}

#[inline]
fn validate_publish_topic(topic: &str) -> Result<(), Error> {
    if topic.is_empty() {
        return Err(Error::IncorrectPacketFormat);
    }
    if mqttbytes_core::topic::has_invalid_topic_bytes(topic) {
        if !valid_topic(topic) {
            return Err(Error::IncorrectPacketFormat);
        }
        return Err(Error::MalformedPacket);
    }
    Ok(())
}

#[inline]
fn publish_len(v: &PublishRef<'_>) -> Result<usize, Error> {
    validate_publish_topic(v.topic)?;
    if v.qos == QoS::AtMostOnce && v.dup {
        return Err(Error::IncorrectPacketFormat);
    }
    match (v.qos, v.pkid) {
        (QoS::AtMostOnce, Some(_)) | (QoS::AtLeastOnce | QoS::ExactlyOnce, None) => {
            return Err(Error::IncorrectPacketFormat);
        }
        (_, Some(0)) => return Err(Error::PacketIdZero),
        _ => {}
    }
    add(
        add(
            bytes_len(v.topic.as_bytes())?,
            if v.pkid.is_some() { 2 } else { 0 },
        )?,
        v.payload.len(),
    )
}
fn write_connect(v: &ConnectRef<'_>, w: &mut impl WireWrite) -> Result<(), Error> {
    w.write_validated_str("MQTT")?;
    w.write_u8(4)?;
    let mut flags = if v.clean_session { 2 } else { 0 };
    if let Some(will) = v.last_will {
        flags |= 4 | (will.qos as u8) << 3;
        if will.retain {
            flags |= 0x20;
        }
    }
    flags |= match v.auth {
        ConnectAuthRef::None => 0,
        ConnectAuthRef::Username { .. } => 0x80,
        ConnectAuthRef::UsernamePassword { .. } => 0xc0,
    };
    w.write_u8(flags)?;
    w.write_u16(v.keep_alive)?;
    w.write_validated_str(v.client_id)?;
    if let Some(will) = v.last_will {
        w.write_validated_str(will.topic)?;
        w.write_mqtt_bytes(will.message)?;
    }
    match v.auth {
        ConnectAuthRef::None => {}
        ConnectAuthRef::Username { username } => w.write_validated_str(username)?,
        ConnectAuthRef::UsernamePassword { username, password } => {
            w.write_validated_str(username)?;
            w.write_mqtt_bytes(password)?;
        }
    }
    Ok(())
}
