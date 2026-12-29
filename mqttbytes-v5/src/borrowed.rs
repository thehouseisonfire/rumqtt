//! Allocator-free MQTT 5 packet views and slice codec.
//!
//! [`inspect`] and [`decode`] accept a receive slice containing one complete
//! frame followed by optional additional bytes. They never consume or mutate
//! it; successful decode returns the first validated frame and the exact
//! remainder. Incomplete input is reported separately with the additional byte
//! count when the fixed header makes it knowable. Variable fields borrow the
//! frame. Property and repeated-payload views are validated completely before
//! `decode` succeeds and expose infallible, cloneable, restartable, wire-order
//! iterators; each traversal is linear in that field's encoded size.
//!
//! [`PacketRef::encoded_len`] validates constructed packets with checked MQTT
//! length arithmetic. [`PacketRef::encode`] performs that preflight before
//! touching its caller-provided slice, so validation and capacity failures are
//! transactional. The maximum MQTT Remaining Length is 268,435,455 bytes.

use crate::{AuthReasonCode, Error, FixedHeader, PacketType, valid_filter};
use core::slice;
use mqttbytes_core::cursor::{WireWrite, write_fixed_header};
use mqttbytes_core::primitives::{MAX_REMAINING_LENGTH, len_len};
use mqttbytes_core::{QoS, ReadCursor, WriteCursor, checked_add, valid_topic};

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
pub fn inspect(input: &[u8], max_size: Option<u32>) -> Result<FrameInfo, Error> {
    let fixed_header = crate::check(input.iter(), max_size)?;
    Ok(FrameInfo {
        frame_len: fixed_header.frame_length(),
        fixed_header,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyRef<'a> {
    PayloadFormatIndicator(u8),
    MessageExpiryInterval(u32),
    ContentType(&'a str),
    ResponseTopic(&'a str),
    CorrelationData(&'a [u8]),
    SubscriptionIdentifier(usize),
    SessionExpiryInterval(u32),
    AssignedClientIdentifier(&'a str),
    ServerKeepAlive(u16),
    AuthenticationMethod(&'a str),
    AuthenticationData(&'a [u8]),
    RequestProblemInformation(u8),
    WillDelayInterval(u32),
    RequestResponseInformation(u8),
    ResponseInformation(&'a str),
    ServerReference(&'a str),
    ReasonString(&'a str),
    ReceiveMaximum(u16),
    TopicAliasMaximum(u16),
    TopicAlias(u16),
    MaximumQos(u8),
    RetainAvailable(u8),
    UserProperty(&'a str, &'a str),
    MaximumPacketSize(u32),
    WildcardSubscriptionAvailable(u8),
    SubscriptionIdentifiersAvailable(u8),
    SharedSubscriptionAvailable(u8),
}

impl PropertyRef<'_> {
    pub(crate) const fn id(self) -> u8 {
        match self {
            Self::PayloadFormatIndicator(_) => 1,
            Self::MessageExpiryInterval(_) => 2,
            Self::ContentType(_) => 3,
            Self::ResponseTopic(_) => 8,
            Self::CorrelationData(_) => 9,
            Self::SubscriptionIdentifier(_) => 11,
            Self::SessionExpiryInterval(_) => 17,
            Self::AssignedClientIdentifier(_) => 18,
            Self::ServerKeepAlive(_) => 19,
            Self::AuthenticationMethod(_) => 21,
            Self::AuthenticationData(_) => 22,
            Self::RequestProblemInformation(_) => 23,
            Self::WillDelayInterval(_) => 24,
            Self::RequestResponseInformation(_) => 25,
            Self::ResponseInformation(_) => 26,
            Self::ServerReference(_) => 28,
            Self::ReasonString(_) => 31,
            Self::ReceiveMaximum(_) => 33,
            Self::TopicAliasMaximum(_) => 34,
            Self::TopicAlias(_) => 35,
            Self::MaximumQos(_) => 36,
            Self::RetainAvailable(_) => 37,
            Self::UserProperty(..) => 38,
            Self::MaximumPacketSize(_) => 39,
            Self::WildcardSubscriptionAvailable(_) => 40,
            Self::SubscriptionIdentifiersAvailable(_) => 41,
            Self::SharedSubscriptionAvailable(_) => 42,
        }
    }
}

// These fields describe the typed owned model. Repeated values continue to
// borrow their original collections.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum PropertyField<'a> {
    Single(Option<PropertyRef<'a>>),
    Users(&'a [(alloc::string::String, alloc::string::String)]),
    SubscriptionIds(&'a [usize]),
}

#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
struct PropertyFieldsIter<'a> {
    fields: slice::Iter<'a, PropertyField<'a>>,
    index: usize,
}

#[cfg(feature = "alloc")]
impl<'a> Iterator for PropertyFieldsIter<'a> {
    type Item = PropertyRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let property = match *self.fields.as_slice().first()? {
                PropertyField::Single(value) => {
                    self.fields.next();
                    if value.is_some() {
                        return value;
                    }
                    continue;
                }
                PropertyField::Users(values) => values
                    .get(self.index)
                    .map(|(key, value)| PropertyRef::UserProperty(key, value)),
                PropertyField::SubscriptionIds(values) => values
                    .get(self.index)
                    .map(|value| PropertyRef::SubscriptionIdentifier(*value)),
            };
            if property.is_some() {
                self.index += 1;
                return property;
            }
            self.fields.next();
            self.index = 0;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PropertiesBacking<'a> {
    Wire(&'a [u8]),
    Slice(&'a [PropertyRef<'a>]),
    #[cfg(feature = "alloc")]
    Fields(&'a [PropertyField<'a>]),
}
#[derive(Debug, Clone, Copy)]
pub struct PropertiesRef<'a>(PropertiesBacking<'a>);
impl<'a> PropertiesRef<'a> {
    #[must_use]
    pub const fn empty() -> Self {
        Self(PropertiesBacking::Slice(&[]))
    }
    #[must_use]
    pub const fn from_slice(v: &'a [PropertyRef<'a>]) -> Self {
        Self(PropertiesBacking::Slice(v))
    }
    #[cfg(feature = "alloc")]
    pub(crate) const fn from_fields(fields: &'a [PropertyField<'a>]) -> Self {
        Self(PropertiesBacking::Fields(fields))
    }

    fn omit_when_empty(self) -> bool {
        #[cfg(feature = "alloc")]
        if matches!(self.0, PropertiesBacking::Fields(_)) {
            return false;
        }
        self.is_empty()
    }

    #[must_use]
    pub fn iter(&self) -> PropertiesIter<'a> {
        match self.0 {
            PropertiesBacking::Wire(v) => {
                PropertiesIter(PropertiesIterInner::Wire(ReadCursor::new(v)))
            }
            PropertiesBacking::Slice(v) => PropertiesIter(PropertiesIterInner::Slice(v.iter())),
            #[cfg(feature = "alloc")]
            PropertiesBacking::Fields(fields) => {
                PropertiesIter(PropertiesIterInner::Fields(PropertyFieldsIter {
                    fields: fields.iter(),
                    index: 0,
                }))
            }
        }
    }
    #[must_use]
    #[cfg_attr(
        not(feature = "alloc"),
        allow(
            clippy::missing_const_for_fn,
            reason = "The alloc tier checks typed property fields through an iterator"
        )
    )]
    pub fn is_empty(&self) -> bool {
        match self.0 {
            PropertiesBacking::Wire(value) => value.is_empty(),
            PropertiesBacking::Slice(value) => value.is_empty(),
            #[cfg(feature = "alloc")]
            PropertiesBacking::Fields(_) => self.iter().next().is_none(),
        }
    }
}

impl<'a> IntoIterator for &PropertiesRef<'a> {
    type Item = PropertyRef<'a>;
    type IntoIter = PropertiesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl Default for PropertiesRef<'_> {
    fn default() -> Self {
        Self::empty()
    }
}
#[derive(Debug, Clone)]
pub struct PropertiesIter<'a>(PropertiesIterInner<'a>);

#[derive(Debug, Clone)]
enum PropertiesIterInner<'a> {
    #[cfg(feature = "alloc")]
    Fields(PropertyFieldsIter<'a>),
    Wire(ReadCursor<'a>),
    Slice(slice::Iter<'a, PropertyRef<'a>>),
}
impl<'a> Iterator for PropertiesIter<'a> {
    type Item = PropertyRef<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            #[cfg(feature = "alloc")]
            PropertiesIterInner::Fields(iter) => iter.next(),
            PropertiesIterInner::Slice(v) => v.next().copied(),
            PropertiesIterInner::Wire(v) if v.remaining() == 0 => None,
            PropertiesIterInner::Wire(v) => read_property(v).ok(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribeFilterRef<'a> {
    pub path: &'a str,
    pub qos: QoS,
    pub nolocal: bool,
    pub preserve_retain: bool,
    pub retain_forward_rule: u8,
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
    pub const fn from_slice(v: &'a [SubscribeFilterRef<'a>]) -> Self {
        Self(FiltersBacking::Slice(v))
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
            SubscribeFiltersIterInner::Slice(v) => v.next().copied(),
            SubscribeFiltersIterInner::Wire(v) if v.remaining() == 0 => None,
            SubscribeFiltersIterInner::Wire(v) => {
                let path = v.read_mqtt_str().ok()?;
                let o = v.read_u8().ok()?;
                Some(SubscribeFilterRef {
                    path,
                    qos: qos(o & 3).ok()?,
                    nolocal: o & 4 != 0,
                    preserve_retain: o & 8 != 0,
                    retain_forward_rule: (o >> 4) & 3,
                })
            }
        }
    }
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
    pub const fn from_slice(v: &'a [&'a str]) -> Self {
        Self(TopicsBacking::Slice(v))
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
enum ReasonsBacking<'a> {
    Wire(&'a [u8]),
    Slice(&'a [u8]),
}
#[derive(Debug, Clone, Copy)]
pub struct ReasonCodesRef<'a>(ReasonsBacking<'a>);
impl<'a> ReasonCodesRef<'a> {
    const fn as_slice(&self) -> &'a [u8] {
        match self.0 {
            ReasonsBacking::Wire(values) | ReasonsBacking::Slice(values) => values,
        }
    }

    #[must_use]
    pub const fn from_slice(v: &'a [u8]) -> Self {
        Self(ReasonsBacking::Slice(v))
    }
    #[must_use]
    pub fn iter(&self) -> ReasonCodesIter<'a> {
        ReasonCodesIter(self.as_slice().iter())
    }
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl<'a> IntoIterator for &ReasonCodesRef<'a> {
    type Item = u8;
    type IntoIter = ReasonCodesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Debug, Clone)]
pub struct ReasonCodesIter<'a>(slice::Iter<'a, u8>);

impl Iterator for ReasonCodesIter<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().copied()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LastWillRef<'a> {
    pub topic: &'a str,
    pub message: &'a [u8],
    pub qos: QoS,
    pub retain: bool,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy, Default)]
pub enum ConnectAuthRef<'a> {
    #[default]
    None,
    Username {
        username: &'a str,
    },
    Password {
        password: &'a [u8],
    },
    UsernamePassword {
        username: &'a str,
        password: &'a [u8],
    },
}
#[derive(Debug, Clone, Copy)]
pub struct ConnectRef<'a> {
    pub keep_alive: u16,
    pub client_id: &'a str,
    pub clean_start: bool,
    pub properties: PropertiesRef<'a>,
    pub last_will: Option<LastWillRef<'a>>,
    pub auth: ConnectAuthRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct ConnAckRef<'a> {
    pub session_present: bool,
    pub reason: u8,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct PublishRef<'a> {
    pub dup: bool,
    pub qos: QoS,
    pub retain: bool,
    pub topic: &'a str,
    pub pkid: Option<u16>,
    pub payload: &'a [u8],
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct AckRef<'a> {
    pub pkid: u16,
    pub reason: u8,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct SubscribeRef<'a> {
    pub pkid: u16,
    pub filters: SubscribeFiltersRef<'a>,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct ReasonAckRef<'a> {
    pub pkid: u16,
    pub reasons: ReasonCodesRef<'a>,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct UnsubscribeRef<'a> {
    pub pkid: u16,
    pub filters: TopicFiltersRef<'a>,
    pub properties: PropertiesRef<'a>,
}
#[derive(Debug, Clone, Copy)]
pub struct DisconnectRef<'a> {
    pub reason: u8,
    pub properties: PropertiesRef<'a>,
}

impl DisconnectRef<'_> {
    /// Returns the exact size used by [`Self::encode_compact`].
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid reason, property section or packet length.
    pub fn compact_encoded_len(&self) -> Result<usize, Error> {
        self.compact_plan().map(|plan| plan.size)
    }

    /// Encodes the shortest DISCONNECT that preserves the reason and all properties.
    /// With no properties, a normal disconnect takes two bytes and any other
    /// reason takes three (MQTT 5 §3.14.2.2.1).
    ///
    /// # Errors
    ///
    /// Invalid packets and insufficient capacity leave the destination unchanged.
    pub fn encode_compact(&self, out: &mut [u8]) -> Result<usize, Error> {
        PacketRef::Disconnect(*self).encode_with_plan(self.compact_plan()?, out)
    }

    fn compact_plan(&self) -> Result<EncodePlan, Error> {
        let mut plan = PacketRef::Disconnect(*self).preflight()?;
        if plan.property_lengths.packet == 0 {
            plan.remaining = usize::from(self.reason != 0);
            plan.size = frame_len(plan.remaining)?;
        }
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AuthRef<'a> {
    pub reason: u8,
    pub properties: PropertiesRef<'a>,
}

#[derive(Debug, Clone, Copy)]
pub enum PacketRef<'a> {
    Auth(AuthRef<'a>),
    Connect(ConnectRef<'a>),
    ConnAck(ConnAckRef<'a>),
    Publish(PublishRef<'a>),
    PubAck(AckRef<'a>),
    PubRec(AckRef<'a>),
    PubRel(AckRef<'a>),
    PubComp(AckRef<'a>),
    Subscribe(SubscribeRef<'a>),
    SubAck(ReasonAckRef<'a>),
    Unsubscribe(UnsubscribeRef<'a>),
    UnsubAck(ReasonAckRef<'a>),
    PingReq,
    PingResp,
    Disconnect(DisconnectRef<'a>),
}

#[derive(Clone, Copy)]
pub(crate) enum Location {
    Connect,
    Will,
    ConnAck,
    SuccessfulConnAck,
    Publish,
    PubAck,
    Subscribe,
    SubAck,
    Unsubscribe,
    UnsubAck,
    Disconnect,
    Auth,
}

impl Location {
    const fn connack(reason: u8) -> Self {
        if reason == 0 {
            Self::SuccessfulConnAck
        } else {
            Self::ConnAck
        }
    }
}

/// Validates and decodes the first frame, returning the remaining input.
///
/// # Errors
///
/// Returns an error for incomplete input, an invalid packet, or an exceeded size limit.
pub fn decode(input: &[u8], max_size: Option<u32>) -> Result<(PacketRef<'_>, &[u8]), Error> {
    let info = inspect(input, max_size)?;
    let frame = &input[..info.frame_len];
    let remainder = &input[info.frame_len..];
    Ok((decode_frame(frame, info.fixed_header)?, remainder))
}

pub(crate) fn decode_frame(
    frame: &[u8],
    fixed_header: FixedHeader,
) -> Result<PacketRef<'_>, Error> {
    let ty = fixed_header.packet_type()?;
    let mut c = ReadCursor::new(&frame[fixed_header.header_len..]);
    let packet = match ty {
        PacketType::Connect => PacketRef::Connect(decode_connect(&mut c, |_| {}, |_| {})?),
        PacketType::ConnAck => PacketRef::ConnAck(decode_connack(&mut c, |_| {})?),
        PacketType::Publish => {
            PacketRef::Publish(decode_publish::<true>(frame[0], &mut c, |_| ())?)
        }
        PacketType::PubAck | PacketType::PubRec | PacketType::PubRel | PacketType::PubComp => {
            let ack = decode_ack(&mut c, ty, |_| {})?;
            match ty {
                PacketType::PubAck => PacketRef::PubAck(ack),
                PacketType::PubRec => PacketRef::PubRec(ack),
                PacketType::PubRel => PacketRef::PubRel(ack),
                _ => PacketRef::PubComp(ack),
            }
        }
        PacketType::Subscribe => PacketRef::Subscribe(decode_subscribe(&mut c, |_| {}, |_| {})?),
        PacketType::SubAck => PacketRef::SubAck(decode_reason_ack(&mut c, Location::SubAck)?),
        PacketType::Unsubscribe => {
            PacketRef::Unsubscribe(decode_unsubscribe(&mut c, |_| {}, |_| {})?)
        }
        PacketType::UnsubAck => PacketRef::UnsubAck(decode_reason_ack(&mut c, Location::UnsubAck)?),
        PacketType::PingReq | PacketType::PingResp => {
            if c.remaining() != 0 {
                return Err(Error::PayloadSizeIncorrect);
            }
            if matches!(ty, PacketType::PingReq) {
                PacketRef::PingReq
            } else {
                PacketRef::PingResp
            }
        }
        PacketType::Disconnect => {
            let (reason, properties) = decode_disconnect(&mut c, |_| {})?;
            PacketRef::Disconnect(DisconnectRef { reason, properties })
        }
        PacketType::Auth => {
            let (reason, properties) = decode_auth(&mut c, |_| {})?;
            PacketRef::Auth(AuthRef {
                reason: reason.wire_code(),
                properties,
            })
        }
    };
    Ok(packet)
}

pub(crate) fn decode_connect<'a>(
    c: &mut ReadCursor<'a>,
    visit_properties: impl FnMut(PropertyRef<'a>),
    visit_will_properties: impl FnMut(PropertyRef<'a>),
) -> Result<ConnectRef<'a>, Error> {
    if c.read_mqtt_str()? != "MQTT" {
        return Err(Error::InvalidProtocol);
    }
    let level = c.read_u8()?;
    if level != 5 {
        return Err(Error::InvalidProtocolLevel(level));
    }
    let flags = c.read_u8()?;
    validate_connect_flags(flags)?;
    let keep_alive = c.read_u16()?;
    let (properties, _) = visit_property_section(c, Location::Connect, visit_properties)?;
    let client_id = c.read_mqtt_str()?;
    let clean_start = flags & 2 != 0;
    let last_will = if flags & 4 != 0 {
        let (properties, validation) =
            visit_property_section(c, Location::Will, visit_will_properties)?;
        let topic = c.read_mqtt_str()?;
        let message = c.read_mqtt_bytes()?;
        validate_will_content(topic, validation.utf8, message)?;
        Some(LastWillRef {
            topic,
            message,
            qos: qos((flags >> 3) & 3)?,
            retain: flags & 0x20 != 0,
            properties,
        })
    } else {
        None
    };
    let auth = match (flags & 0x80 != 0, flags & 0x40 != 0) {
        (false, false) => ConnectAuthRef::None,
        (true, false) => ConnectAuthRef::Username {
            username: c.read_mqtt_str()?,
        },
        (true, true) => ConnectAuthRef::UsernamePassword {
            username: c.read_mqtt_str()?,
            password: c.read_mqtt_bytes()?,
        },
        (false, true) => ConnectAuthRef::Password {
            password: c.read_mqtt_bytes()?,
        },
    };
    if c.remaining() != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    Ok(ConnectRef {
        keep_alive,
        client_id,
        clean_start,
        properties,
        last_will,
        auth,
    })
}

pub(crate) fn decode_connack<'a>(
    c: &mut ReadCursor<'a>,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<ConnAckRef<'a>, Error> {
    if c.remaining() < 3 {
        return Err(Error::PayloadRequired);
    }
    let flags = c.read_u8()?;
    if flags & 0xfe != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    let session_present = flags & 1 != 0;
    let reason = c.read_u8()?;
    let location = Location::connack(reason);
    valid_reason(location, reason)?;
    if session_present && reason != 0 {
        return Err(Error::ProtocolError);
    }
    let (properties, _) = visit_property_section(c, location, visit)?;
    if c.remaining() != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    Ok(ConnAckRef {
        session_present,
        reason,
        properties,
    })
}
#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn visit_publish_frame<'a>(
    frame: &'a [u8],
    header: FixedHeader,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<PublishRef<'a>, Error> {
    decode_publish::<false>(
        header.byte1,
        &mut ReadCursor::new(&frame[header.header_len..]),
        visit,
    )
}

#[inline]
fn decode_publish<'a, const VALIDATE_PAYLOAD: bool>(
    byte: u8,
    c: &mut ReadCursor<'a>,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<PublishRef<'a>, Error> {
    let qos = qos((byte >> 1) & 3).map_err(|_| Error::MalformedPacket)?;

    let topic = core::str::from_utf8(c.read_mqtt_bytes()?)
        .map_err(|source| Error::TopicNotUtf8 { source })?;
    validate_publish_topic_bytes(topic)?;
    let pkid = if qos == QoS::AtMostOnce {
        None
    } else {
        Some(packet_id(c)?)
    };
    let (properties, payload) = if let Some((0, payload)) = c.rest().split_first() {
        validate_publish_topic_alias(topic, false)?;
        (PropertiesRef::empty(), payload)
    } else {
        let (properties, validation) = visit_property_section(c, Location::Publish, visit)?;
        validate_publish_topic_alias(topic, validation.has(35))?;
        let payload = c.rest();
        if VALIDATE_PAYLOAD {
            validate_payload_format(validation.utf8, payload)?;
        }
        (properties, payload)
    };
    Ok(PublishRef {
        dup: byte & 8 != 0,
        qos,
        retain: byte & 1 != 0,
        topic,
        pkid,
        payload,
        properties,
    })
}
#[inline]
pub(crate) fn decode_ack<'a>(
    c: &mut ReadCursor<'a>,
    ty: PacketType,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<AckRef<'a>, Error> {
    let pkid = packet_id(c)?;
    if c.remaining() == 0 {
        return Ok(AckRef {
            pkid,
            reason: 0,
            properties: PropertiesRef::empty(),
        });
    }
    let reason = c.read_u8()?;
    valid_ack_reason(ty, reason)?;
    let properties = if c.remaining() == 0 {
        PropertiesRef::empty()
    } else {
        visit_property_section(c, Location::PubAck, visit)?.0
    };
    if c.remaining() != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    Ok(AckRef {
        pkid,
        reason,
        properties,
    })
}
pub(crate) fn decode_disconnect<'a>(
    c: &mut ReadCursor<'a>,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<(u8, PropertiesRef<'a>), Error> {
    if c.remaining() == 0 {
        return Ok((0, PropertiesRef::empty()));
    }
    let reason = c.read_u8()?;
    valid_reason(Location::Disconnect, reason)?;
    let props = if c.remaining() == 0 {
        PropertiesRef::empty()
    } else {
        visit_property_section(c, Location::Disconnect, visit)?.0
    };
    if c.remaining() != 0 {
        return Err(Error::IncorrectPacketFormat);
    }
    Ok((reason, props))
}

pub(crate) fn decode_auth<'a>(
    c: &mut ReadCursor<'a>,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<(AuthReasonCode, PropertiesRef<'a>), Error> {
    // MQTT 5 §3.15.2.1 allows a property-free AUTH Success to omit its
    // variable header. Both wire forms decode to the same packet. During
    // reauthentication, the client checks for the negotiated method before
    // completing the exchange (MQTT-4.12.0-5).
    if c.remaining() == 0 {
        return Ok((AuthReasonCode::Success, PropertiesRef::empty()));
    }

    let reason = c.read_u8()?;
    let reason = AuthReasonCode::from_wire(reason).ok_or(Error::InvalidReason(reason))?;
    let len = c.read_variable_integer()?;
    let raw = c.read_slice(len)?;
    if c.remaining() != 0 {
        return Err(Error::MalformedPacket);
    }
    if reason == AuthReasonCode::Success && raw.is_empty() {
        return Ok((reason, PropertiesRef::empty()));
    }
    let validation = match visit_properties(raw, Location::Auth, visit) {
        Ok(validation) => validation,
        Err(Error::ProtocolError) => return Err(Error::AuthProtocolError(reason)),
        Err(error) => return Err(error),
    };
    if !validation.has(21) {
        return Err(Error::MissingAuthenticationMethod(reason));
    }
    Ok((reason, PropertiesRef(PropertiesBacking::Wire(raw))))
}

#[inline]
fn visit_property_section<'a>(
    c: &mut ReadCursor<'a>,
    loc: Location,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<(PropertiesRef<'a>, PropertyValidation), Error> {
    let len = c.read_variable_integer()?;
    if len == 0 && !matches!(loc, Location::Auth) {
        return Ok((PropertiesRef::empty(), PropertyValidation::default()));
    }
    let raw = c.read_slice(len)?;
    let validation = visit_properties(raw, loc, visit)?;
    validation.finish(loc, true)?;
    Ok((PropertiesRef(PropertiesBacking::Wire(raw)), validation))
}

#[cfg(feature = "alloc")]
pub(crate) fn read_owned_property_section<'a>(
    c: &mut ReadCursor<'a>,
    loc: Location,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<(), Error> {
    // Standalone readers can receive a partial length prefix. The cursor's
    // variable-integer reader treats truncation inside a complete frame as malformed.
    let (width, len) = mqttbytes_core::primitives::length(c.rest().iter())?;
    c.read_slice(width)?;
    let raw = c.read_slice(len).map_err(|_| Error::MalformedPacket)?;
    visit_properties(raw, loc, visit)?.finish(loc, false)
}

#[derive(Default)]
struct PropertyValidation {
    seen: u64,
    utf8: bool,
}

impl PropertyValidation {
    const fn has(&self, id: u8) -> bool {
        self.seen & (1 << id) != 0
    }

    #[inline]
    fn push(&mut self, p: PropertyRef<'_>, loc: Location) -> Result<(), Error> {
        let id = p.id();
        if !allowed(loc, id) {
            return Err(Error::InvalidPropertyType(id));
        }
        let repeat = id == 38 || (id == 11 && matches!(loc, Location::Publish));
        if !repeat {
            if self.has(id) {
                return Err(Error::ProtocolError);
            }
            self.seen |= 1 << id;
        }
        self.utf8 |= matches!(p, PropertyRef::PayloadFormatIndicator(1));
        validate_property_value(p)
    }

    #[inline]
    const fn finish(&self, loc: Location, whole_packet: bool) -> Result<(), Error> {
        let auth_required = match loc {
            Location::Auth => whole_packet,
            Location::Connect | Location::SuccessfulConnAck => self.has(22),
            _ => false,
        };
        if auth_required && !self.has(21) {
            return Err(Error::ProtocolError);
        }
        Ok(())
    }
}

#[inline]
fn visit_properties<'a>(
    raw: &'a [u8],
    loc: Location,
    mut visit: impl FnMut(PropertyRef<'a>),
) -> Result<PropertyValidation, Error> {
    let mut c = ReadCursor::new(raw);
    let mut validation = PropertyValidation::default();
    while c.remaining() != 0 {
        let property = read_property(&mut c)?;
        validation.push(property, loc)?;
        visit(property);
    }
    Ok(validation)
}

fn read_property<'a>(c: &mut ReadCursor<'a>) -> Result<PropertyRef<'a>, Error> {
    let id = c.read_variable_integer()?;
    let p = match id {
        1 => PropertyRef::PayloadFormatIndicator(c.read_u8()?),
        2 => PropertyRef::MessageExpiryInterval(c.read_u32()?),
        3 => PropertyRef::ContentType(c.read_mqtt_str()?),
        8 => PropertyRef::ResponseTopic(c.read_mqtt_str()?),
        9 => PropertyRef::CorrelationData(c.read_mqtt_bytes()?),
        11 => PropertyRef::SubscriptionIdentifier(c.read_variable_integer()?),
        17 => PropertyRef::SessionExpiryInterval(c.read_u32()?),
        18 => PropertyRef::AssignedClientIdentifier(c.read_mqtt_str()?),
        19 => PropertyRef::ServerKeepAlive(c.read_u16()?),
        21 => PropertyRef::AuthenticationMethod(c.read_mqtt_str()?),
        22 => PropertyRef::AuthenticationData(c.read_mqtt_bytes()?),
        23 => PropertyRef::RequestProblemInformation(c.read_u8()?),
        24 => PropertyRef::WillDelayInterval(c.read_u32()?),
        25 => PropertyRef::RequestResponseInformation(c.read_u8()?),
        26 => PropertyRef::ResponseInformation(c.read_mqtt_str()?),
        28 => PropertyRef::ServerReference(c.read_mqtt_str()?),
        31 => PropertyRef::ReasonString(c.read_mqtt_str()?),
        33 => PropertyRef::ReceiveMaximum(c.read_u16()?),
        34 => PropertyRef::TopicAliasMaximum(c.read_u16()?),
        35 => PropertyRef::TopicAlias(c.read_u16()?),
        36 => PropertyRef::MaximumQos(c.read_u8()?),
        37 => PropertyRef::RetainAvailable(c.read_u8()?),
        38 => PropertyRef::UserProperty(c.read_mqtt_str()?, c.read_mqtt_str()?),
        39 => PropertyRef::MaximumPacketSize(c.read_u32()?),
        40 => PropertyRef::WildcardSubscriptionAvailable(c.read_u8()?),
        41 => PropertyRef::SubscriptionIdentifiersAvailable(c.read_u8()?),
        42 => PropertyRef::SharedSubscriptionAvailable(c.read_u8()?),
        _ => {
            return Err(u8::try_from(id).map_or(
                Error::InvalidPropertyIdentifier(id),
                Error::InvalidPropertyType,
            ));
        }
    };
    Ok(p)
}
#[inline]
pub(crate) fn validate_property_value(p: PropertyRef<'_>) -> Result<(), Error> {
    match p {
        PropertyRef::PayloadFormatIndicator(v)
        | PropertyRef::RequestProblemInformation(v)
        | PropertyRef::RequestResponseInformation(v)
        | PropertyRef::MaximumQos(v)
        | PropertyRef::RetainAvailable(v)
        | PropertyRef::WildcardSubscriptionAvailable(v)
        | PropertyRef::SubscriptionIdentifiersAvailable(v)
        | PropertyRef::SharedSubscriptionAvailable(v)
            if v > 1 =>
        {
            Err(Error::ProtocolError)
        }
        PropertyRef::TopicAlias(0) => Err(Error::TopicAliasInvalid),
        PropertyRef::ReceiveMaximum(0)
        | PropertyRef::MaximumPacketSize(0)
        | PropertyRef::SubscriptionIdentifier(0) => Err(Error::ProtocolError),
        PropertyRef::SubscriptionIdentifier(v) if v > MAX_REMAINING_LENGTH => {
            Err(Error::PayloadTooLong)
        }
        PropertyRef::ResponseTopic(v) if v.is_empty() || !valid_topic(v) => {
            Err(Error::ProtocolError)
        }
        _ => Ok(()),
    }
}
const fn allowed(loc: Location, id: u8) -> bool {
    match loc {
        Location::Connect => matches!(id, 17 | 33 | 39 | 34 | 25 | 23 | 38 | 21 | 22),
        Location::Will => matches!(id, 24 | 1 | 2 | 3 | 8 | 9 | 38),
        Location::ConnAck | Location::SuccessfulConnAck => matches!(
            id,
            17 | 33 | 36 | 37 | 39 | 18 | 34 | 31 | 38 | 40 | 41 | 42 | 19 | 26 | 28 | 21 | 22
        ),
        Location::Publish => matches!(id, 1 | 2 | 35 | 8 | 9 | 38 | 11 | 3),
        Location::PubAck | Location::SubAck | Location::UnsubAck => matches!(id, 31 | 38),
        Location::Subscribe => matches!(id, 11 | 38),
        Location::Unsubscribe => id == 38,
        Location::Disconnect => matches!(id, 17 | 31 | 38 | 28),
        Location::Auth => matches!(id, 21 | 22 | 31 | 38),
    }
}

fn visit_filters<'a>(
    raw: &'a [u8],
    mut visit: impl FnMut(SubscribeFilterRef<'a>),
) -> Result<(), Error> {
    if raw.is_empty() {
        return Err(Error::EmptySubscription);
    }
    let mut c = ReadCursor::new(raw);
    while c.remaining() != 0 {
        let path = c.read_mqtt_str()?;
        let options = c.read_u8()?;
        if options & 0xc0 != 0 {
            return Err(Error::IncorrectPacketFormat);
        }
        let retain_forward_rule = (options >> 4) & 3;
        if retain_forward_rule == 3 {
            return Err(Error::InvalidRetainForwardRule(retain_forward_rule));
        }
        let qos = qos(options & 3)?;
        let nolocal = options & 4 != 0;
        validate_subscribe_filter(path, nolocal)?;
        visit(SubscribeFilterRef {
            path,
            qos,
            nolocal,
            preserve_retain: options & 8 != 0,
            retain_forward_rule,
        });
    }
    Ok(())
}

pub(crate) fn decode_subscribe<'a>(
    cursor: &mut ReadCursor<'a>,
    visit_properties: impl FnMut(PropertyRef<'a>),
    visit_filter: impl FnMut(SubscribeFilterRef<'a>),
) -> Result<SubscribeRef<'a>, Error> {
    let pkid = packet_id(cursor)?;
    let (properties, _) = visit_property_section(cursor, Location::Subscribe, visit_properties)?;
    let raw = cursor.rest();
    visit_filters(raw, visit_filter)?;
    Ok(SubscribeRef {
        pkid,
        filters: SubscribeFiltersRef(FiltersBacking::Wire(raw)),
        properties,
    })
}

pub(crate) fn decode_unsubscribe<'a>(
    cursor: &mut ReadCursor<'a>,
    visit_properties: impl FnMut(PropertyRef<'a>),
    mut visit: impl FnMut(&'a str),
) -> Result<UnsubscribeRef<'a>, Error> {
    let pkid = packet_id(cursor)?;
    let (properties, _) = visit_property_section(cursor, Location::Unsubscribe, visit_properties)?;
    let raw = cursor.rest();
    if raw.is_empty() {
        return Err(Error::EmptyUnsubscription);
    }
    while cursor.remaining() != 0 {
        let filter = core::str::from_utf8(cursor.read_mqtt_bytes()?)
            .map_err(|source| Error::TopicNotUtf8 { source })?;
        if !valid_filter(filter) {
            return Err(invalid_filter(filter));
        }
        visit(filter);
    }
    Ok(UnsubscribeRef {
        pkid,
        filters: TopicFiltersRef(TopicsBacking::Wire(raw)),
        properties,
    })
}

#[inline]
pub(crate) fn read_reason_ack<'a>(
    cursor: &mut ReadCursor<'a>,
    loc: Location,
    visit: impl FnMut(PropertyRef<'a>),
) -> Result<(u16, PropertiesRef<'a>, &'a [u8]), Error> {
    let pkid = packet_id(cursor)?;
    let (properties, _) = visit_property_section(cursor, loc, visit)?;
    Ok((pkid, properties, cursor.rest()))
}

fn decode_reason_ack<'a>(
    cursor: &mut ReadCursor<'a>,
    loc: Location,
) -> Result<ReasonAckRef<'a>, Error> {
    let (pkid, properties, reasons) = read_reason_ack(cursor, loc, |_| {})?;
    validate_reasons(reasons, loc)?;
    Ok(ReasonAckRef {
        pkid,
        properties,
        reasons: ReasonCodesRef(ReasonsBacking::Wire(reasons)),
    })
}
fn validate_reasons(raw: &[u8], loc: Location) -> Result<(), Error> {
    if raw.is_empty() {
        return Err(Error::PayloadRequired);
    }
    for r in raw {
        valid_reason(loc, *r)?;
    }
    Ok(())
}
const fn valid_reason(loc: Location, r: u8) -> Result<(), Error> {
    let valid = match loc {
        Location::ConnAck | Location::SuccessfulConnAck => {
            matches!(r,0|128..=138|140|144|149|151|153..=157|159)
        }
        Location::SubAck => matches!(
            r,
            0..=2 | 128 | 131 | 135 | 143 | 145 | 151 | 158 | 161 | 162
        ),
        Location::UnsubAck => matches!(r, 0 | 17 | 128 | 131 | 135 | 143 | 145),
        Location::Disconnect => matches!(r,0|4|128..=131|135|137|139|141..=144|147..=162),
        Location::Auth => AuthReasonCode::from_wire(r).is_some(),
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(match loc {
            Location::ConnAck | Location::SuccessfulConnAck => Error::InvalidConnectReturnCode(r),
            Location::SubAck | Location::UnsubAck => Error::InvalidSubscribeReasonCode(r),
            _ => Error::InvalidReason(r),
        })
    }
}
const fn valid_ack_reason(ty: PacketType, r: u8) -> Result<(), Error> {
    let valid = match ty {
        PacketType::PubAck | PacketType::PubRec => {
            matches!(r, 0 | 16 | 128 | 131 | 135 | 144 | 145 | 151 | 153)
        }
        PacketType::PubRel | PacketType::PubComp => matches!(r, 0 | 146),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidConnectReturnCode(r))
    }
}
pub(crate) const fn validate_flags(ty: PacketType, b: u8) -> Result<(), Error> {
    let f = b & 15;
    let valid = match ty {
        PacketType::Publish => true,
        PacketType::PubRel | PacketType::Subscribe | PacketType::Unsubscribe => f == 2,
        _ => f == 0,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::IncorrectPacketFormat)
    }
}
const fn validate_connect_flags(f: u8) -> Result<(), Error> {
    if f & 1 != 0 || (f & 4 == 0 && f & 0x38 != 0) {
        Err(Error::IncorrectPacketFormat)
    } else {
        Ok(())
    }
}
#[inline]
pub(crate) fn packet_id(c: &mut ReadCursor<'_>) -> Result<u16, Error> {
    let v = c.read_u16()?;
    if v == 0 {
        Err(Error::PacketIdZero)
    } else {
        Ok(v)
    }
}
fn qos(v: u8) -> Result<QoS, Error> {
    mqttbytes_core::qos(v).ok_or(Error::InvalidQoS(v))
}
#[inline]
fn add(a: usize, b: usize) -> Result<usize, Error> {
    checked_add(a, b).map_err(Error::from)
}
fn invalid_filter(filter: &str) -> Error {
    if filter.as_bytes().contains(&0) {
        Error::MalformedPacket
    } else {
        Error::IncorrectPacketFormat
    }
}

pub(crate) fn validate_subscribe_filter(filter: &str, nolocal: bool) -> Result<(), Error> {
    if !valid_filter(filter) {
        return Err(invalid_filter(filter));
    }
    if nolocal && filter.starts_with("$share/") {
        return Err(Error::ProtocolError);
    }
    Ok(())
}

#[inline]
pub(crate) fn string_len(v: &str) -> Result<usize, Error> {
    if v.as_bytes().contains(&0) {
        return Err(Error::MalformedPacket);
    }
    bytes_len(v.as_bytes())
}
#[inline]
pub(crate) const fn bytes_len(v: &[u8]) -> Result<usize, Error> {
    if v.len() > u16::MAX as usize {
        Err(Error::PayloadTooLong)
    } else {
        Ok(2 + v.len())
    }
}

impl PacketRef<'_> {
    #[must_use]
    pub const fn packet_type(&self) -> PacketType {
        match self {
            Self::Auth(_) => PacketType::Auth,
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
            Self::Disconnect(_) => PacketType::Disconnect,
        }
    }
    /// Returns the exact encoded size, including the fixed header.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet violates a wire rule or length limit.
    pub fn encoded_len(&self) -> Result<usize, Error> {
        self.preflight().map(|plan| plan.size)
    }

    #[inline]
    fn preflight(&self) -> Result<EncodePlan, Error> {
        let mut property_lengths = PropertyLengths::default();
        let remaining = remaining_len(self, &mut property_lengths)?;
        Ok(EncodePlan {
            remaining,
            size: frame_len(remaining)?,
            property_lengths,
        })
    }
    /// Encodes into the prefix of the destination slice.
    ///
    /// # Errors
    ///
    /// Returns an error without changing the destination if preflight fails or the slice is too short.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, Error> {
        self.encode_with_plan(self.preflight()?, out)
    }

    #[inline]
    fn encode_with_plan(&self, plan: EncodePlan, out: &mut [u8]) -> Result<usize, Error> {
        let required = plan.size;
        if out.len() < required {
            return Err(Error::InsufficientCapacity {
                required,
                available: out.len(),
            });
        }
        let mut w = WriteCursor::new(&mut out[..required]);
        self.write_frame(plan, &mut w)?;
        debug_assert_eq!(w.position(), required);
        Ok(required)
    }

    #[inline]
    fn write_frame(&self, plan: EncodePlan, w: &mut impl WireWrite) -> Result<(), Error> {
        write_fixed_header(w, first_byte(self), plan.remaining)?;
        write_packet(self, plan, w)
    }

    #[cfg(feature = "alloc")]
    #[inline]
    pub(crate) fn write_owned(
        &self,
        output: &mut bytes::BytesMut,
        max: Option<u32>,
    ) -> Result<usize, Error> {
        let plan = match self {
            Self::Disconnect(value) if max.is_some_and(|limit| limit < 4) => {
                value.compact_plan()?
            }
            _ => self.preflight()?,
        };
        let size = plan.size;
        if let Some(max) = max
            && size > max as usize
        {
            return Err(Error::OutgoingPacketTooLarge {
                pkt_size: u32::try_from(size).unwrap_or(u32::MAX),
                max,
            });
        }
        crate::transactional_write(output, |output| self.write_frame(plan, output))?;
        Ok(size)
    }

    /// Explicitly allocates and converts this view into the compatibility packet model.
    ///
    /// # Errors
    ///
    /// Returns an error if a manually constructed packet view violates a wire rule or length limit.
    #[cfg(feature = "alloc")]
    pub fn to_owned(self) -> Result<crate::v5::Packet, Error> {
        crate::v5::Packet::try_from(self)
    }
}

#[cfg(feature = "alloc")]
impl TryFrom<PacketRef<'_>> for crate::v5::Packet {
    type Error = Error;

    fn try_from(packet: PacketRef<'_>) -> Result<Self, Self::Error> {
        packet.encoded_len()?;
        Self::from_borrowed_copy(packet)
    }
}
#[inline]
fn frame_len(remaining: usize) -> Result<usize, Error> {
    if remaining > MAX_REMAINING_LENGTH {
        return Err(Error::PayloadTooLong);
    }
    add(1 + len_len(remaining), remaining)
}

const fn first_byte(p: &PacketRef<'_>) -> u8 {
    match p {
        PacketRef::Connect(_) => 0x10,
        PacketRef::ConnAck(_) => 0x20,
        PacketRef::Publish(v) => publish_byte(v),
        PacketRef::PubAck(_) => 0x40,
        PacketRef::PubRec(_) => 0x50,
        PacketRef::PubRel(_) => 0x62,
        PacketRef::PubComp(_) => 0x70,
        PacketRef::Subscribe(_) => 0x82,
        PacketRef::SubAck(_) => 0x90,
        PacketRef::Unsubscribe(_) => 0xa2,
        PacketRef::UnsubAck(_) => 0xb0,
        PacketRef::PingReq => 0xc0,
        PacketRef::PingResp => 0xd0,
        PacketRef::Disconnect(_) => 0xe0,
        PacketRef::Auth(_) => 0xf0,
    }
}
#[derive(Default, Clone, Copy)]
struct PropertyLengths {
    packet: usize,
    will: usize,
}

#[derive(Clone, Copy)]
struct EncodePlan {
    remaining: usize,
    size: usize,
    property_lengths: PropertyLengths,
}

#[inline]
fn remaining_len(p: &PacketRef<'_>, lengths: &mut PropertyLengths) -> Result<usize, Error> {
    match p {
        PacketRef::Connect(v) => connect_len(v, lengths),
        PacketRef::ConnAck(v) => {
            let location = Location::connack(v.reason);
            valid_reason(location, v.reason)?;
            if v.session_present && v.reason != 0 {
                return Err(Error::ProtocolError);
            }
            add(
                2,
                properties_wire_len(v.properties, location, &mut lengths.packet)?,
            )
        }
        PacketRef::Publish(v) => publish_len::<true>(v, &mut lengths.packet),
        PacketRef::PubAck(v) => ack_len(v, PacketType::PubAck, &mut lengths.packet),
        PacketRef::PubRec(v) => ack_len(v, PacketType::PubRec, &mut lengths.packet),
        PacketRef::PubRel(v) => ack_len(v, PacketType::PubRel, &mut lengths.packet),
        PacketRef::PubComp(v) => ack_len(v, PacketType::PubComp, &mut lengths.packet),
        PacketRef::Subscribe(v) => {
            subscribe_len(v.pkid, v.properties, v.filters.iter(), &mut lengths.packet)
        }
        PacketRef::SubAck(v) => reason_ack_len(v, Location::SubAck, &mut lengths.packet),
        PacketRef::UnsubAck(v) => reason_ack_len(v, Location::UnsubAck, &mut lengths.packet),
        PacketRef::Unsubscribe(v) => {
            unsubscribe_len(v.pkid, v.properties, v.filters.iter(), &mut lengths.packet)
        }
        PacketRef::PingReq | PacketRef::PingResp => Ok(0),
        PacketRef::Disconnect(v) => reason_props_len(
            v.reason,
            v.properties,
            Location::Disconnect,
            &mut lengths.packet,
        ),
        PacketRef::Auth(v) => {
            reason_props_len(v.reason, v.properties, Location::Auth, &mut lengths.packet)
        }
    }
}
fn connect_len(v: &ConnectRef<'_>, lengths: &mut PropertyLengths) -> Result<usize, Error> {
    let mut n = 10;
    n = add(
        n,
        properties_wire_len(v.properties, Location::Connect, &mut lengths.packet)?,
    )?;
    n = add(n, string_len(v.client_id)?)?;
    if let Some(x) = v.last_will {
        let will_layout = property_layout(x.properties, Location::Will)?;
        validate_will_content(x.topic, will_layout.utf8, x.message)?;
        lengths.will = will_layout.body;
        n = add(n, will_layout.wire_len())?;
        n = add(n, string_len(x.topic)?)?;
        n = add(n, bytes_len(x.message)?)?;
    }
    add(n, connect_auth_len(v.auth)?)
}

#[inline]
pub(crate) fn connect_auth_len(auth: ConnectAuthRef<'_>) -> Result<usize, Error> {
    match auth {
        ConnectAuthRef::None => Ok(0),
        ConnectAuthRef::Username { username } => string_len(username),
        ConnectAuthRef::Password { password } => bytes_len(password),
        ConnectAuthRef::UsernamePassword { username, password } => {
            add(string_len(username)?, bytes_len(password)?)
        }
    }
}
pub(crate) fn validate_will_content(topic: &str, utf8: bool, message: &[u8]) -> Result<(), Error> {
    if topic.is_empty() || !valid_topic(topic) {
        return Err(Error::IncorrectPacketFormat);
    }
    validate_payload_format(utf8, message)
}

#[inline]
fn subscribe_len<'a>(
    pkid: u16,
    properties: PropertiesRef<'_>,
    filters: impl Iterator<Item = SubscribeFilterRef<'a>>,
    property_body: &mut usize,
) -> Result<usize, Error> {
    if pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    let mut len = add(
        2,
        properties_wire_len(properties, Location::Subscribe, property_body)?,
    )?;
    let header_len = len;
    for filter in filters {
        if filter.retain_forward_rule > 2 {
            return Err(Error::IncorrectPacketFormat);
        }
        validate_subscribe_filter(filter.path, filter.nolocal)?;
        len = add(len, bytes_len(filter.path.as_bytes())? + 1)?;
    }
    if len == header_len {
        return Err(Error::EmptySubscription);
    }
    Ok(len)
}

#[inline]
fn write_subscribe<'a>(
    pkid: u16,
    properties: PropertiesRef<'_>,
    property_body: usize,
    filters: impl Iterator<Item = SubscribeFilterRef<'a>>,
    output: &mut impl WireWrite,
) -> Result<(), Error> {
    output.write_u16(pkid)?;
    write_properties(properties, property_body, output)?;
    for filter in filters {
        output.write_validated_str(filter.path)?;
        output.write_u8(
            (filter.qos as u8)
                | (u8::from(filter.nolocal) << 2)
                | (u8::from(filter.preserve_retain) << 3)
                | (filter.retain_forward_rule << 4),
        )?;
    }
    Ok(())
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_subscribe(
    pkid: u16,
    properties: PropertiesRef<'_>,
    filters: &[crate::v5::SubscribeFilter],
    output: &mut bytes::BytesMut,
    max: Option<u32>,
) -> Result<usize, Error> {
    let filters = filters.iter().map(|filter| SubscribeFilterRef {
        path: &filter.path,
        qos: filter.qos,
        nolocal: filter.nolocal,
        preserve_retain: filter.preserve_retain,
        retain_forward_rule: filter.retain_forward_rule.clone() as u8,
    });
    let mut property_body = 0;
    let remaining = subscribe_len(pkid, properties, filters.clone(), &mut property_body)?;
    let size = check_outgoing_size(remaining, max)?;
    write_fixed_header(output, 0x82, remaining)?;
    write_subscribe(pkid, properties, property_body, filters, output)?;
    Ok(size)
}

#[inline]
fn unsubscribe_len<'a>(
    pkid: u16,
    properties: PropertiesRef<'_>,
    filters: impl Iterator<Item = &'a str>,
    property_body: &mut usize,
) -> Result<usize, Error> {
    if pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    let mut len = add(
        2,
        properties_wire_len(properties, Location::Unsubscribe, property_body)?,
    )?;
    let header_len = len;
    for filter in filters {
        if !valid_filter(filter) {
            return Err(invalid_filter(filter));
        }
        len = add(len, bytes_len(filter.as_bytes())?)?;
    }
    if len == header_len {
        return Err(Error::EmptyUnsubscription);
    }
    Ok(len)
}

#[inline]
fn write_unsubscribe<'a>(
    pkid: u16,
    properties: PropertiesRef<'_>,
    property_body: usize,
    filters: impl Iterator<Item = &'a str>,
    output: &mut impl WireWrite,
) -> Result<(), Error> {
    output.write_u16(pkid)?;
    write_properties(properties, property_body, output)?;
    for filter in filters {
        output.write_validated_str(filter)?;
    }
    Ok(())
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_unsubscribe(
    pkid: u16,
    properties: PropertiesRef<'_>,
    filters: &[alloc::string::String],
    output: &mut bytes::BytesMut,
    max: Option<u32>,
) -> Result<usize, Error> {
    let filters = filters.iter().map(alloc::string::String::as_str);
    let mut property_body = 0;
    let remaining = unsubscribe_len(pkid, properties, filters.clone(), &mut property_body)?;
    let size = check_outgoing_size(remaining, max)?;
    write_fixed_header(output, 0xa2, remaining)?;
    write_unsubscribe(pkid, properties, property_body, filters, output)?;
    Ok(size)
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn check_outgoing_size(remaining: usize, max: Option<u32>) -> Result<usize, Error> {
    let size = frame_len(remaining)?;
    if let Some(max) = max
        && size > max as usize
    {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: u32::try_from(size).unwrap_or(u32::MAX),
            max,
        });
    }
    Ok(size)
}

#[inline]
pub(crate) fn validate_payload_format(is_utf8: bool, payload: &[u8]) -> Result<(), Error> {
    if is_utf8 {
        core::str::from_utf8(payload).map_err(Error::PayloadNotUtf8)?;
    }
    Ok(())
}

#[inline]
fn write_publish(
    value: &PublishRef<'_>,
    properties_size: usize,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    w.write_validated_str(value.topic)?;
    if let Some(pkid) = value.pkid {
        w.write_u16(pkid)?;
    }
    if properties_size == 0 {
        w.write_u8(0)?;
    } else if let PropertiesBacking::Slice(
        [property @ PropertyRef::PayloadFormatIndicator(indicator)],
    ) = value.properties.0
    {
        w.write_slice(&[2, property.id(), *indicator])?;
    } else {
        write_properties(value.properties, properties_size, w)?;
    }
    Ok(w.write_slice(value.payload)?)
}

const fn publish_byte(v: &PublishRef<'_>) -> u8 {
    0x30 | ((v.dup as u8) << 3) | ((v.qos as u8) << 1) | (v.retain as u8)
}

#[cfg(feature = "alloc")]
pub(crate) fn owned_publish_encoded_len(value: &PublishRef<'_>) -> Result<usize, Error> {
    let mut property_body = 0;
    frame_len(publish_len::<false>(value, &mut property_body)?)
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_publish(
    value: &PublishRef<'_>,
    output: &mut bytes::BytesMut,
    max: Option<u32>,
) -> Result<usize, Error> {
    let mut properties = 0;
    // The owned API leaves application payload validation to its caller.
    let remaining = publish_len::<false>(value, &mut properties)?;
    let size = frame_len(remaining)?;
    if let Some(max) = max
        && size > max as usize
    {
        return Err(Error::OutgoingPacketTooLarge {
            pkt_size: u32::try_from(size).unwrap_or(u32::MAX),
            max,
        });
    }
    write_fixed_header(output, publish_byte(value), remaining)?;
    write_publish(value, properties, output)?;
    Ok(size)
}

#[inline]
fn validate_publish_topic_bytes(topic: &str) -> Result<(), Error> {
    if mqttbytes_core::topic::has_invalid_topic_bytes(topic) {
        return Err(Error::MalformedPacket);
    }
    Ok(())
}

#[inline]
const fn validate_publish_topic_alias(topic: &str, has_alias: bool) -> Result<(), Error> {
    if topic.is_empty() && !has_alias {
        return Err(Error::ProtocolError);
    }
    Ok(())
}

/// Returns the encoded PUBLISH size from borrowed fields and a payload length.
///
/// The payload format indicator is validated as a property. This function does
/// not inspect the payload itself.
///
/// # Errors
///
/// Returns an error for invalid header fields, properties, or encoded length.
pub fn publish_encoded_len<'a>(
    topic: &str,
    qos: QoS,
    dup: bool,
    pkid: Option<u16>,
    payload_len: usize,
    properties: impl IntoIterator<Item = PropertyRef<'a>>,
) -> Result<usize, Error> {
    let properties = property_layout_from_iter(properties, Location::Publish)?;
    frame_len(publish_remaining_len(
        topic,
        qos,
        dup,
        pkid,
        payload_len,
        &properties,
    )?)
}

/// Returns the smaller encoded PUBLISH size with its Topic Name or a mapped Topic Alias.
///
/// The topic-only form omits any supplied alias. The alias-only form assumes
/// a mapping is available on the connection and is required for an empty topic.
/// Only the payload length is used.
///
/// # Errors
///
/// Returns an error for invalid header fields or properties, or if neither form
/// fits the MQTT Remaining Length limit.
pub fn publish_minimum_encoded_len<'a>(
    topic: &str,
    qos: QoS,
    dup: bool,
    pkid: Option<u16>,
    payload_len: usize,
    properties: impl IntoIterator<Item = PropertyRef<'a>>,
) -> Result<usize, Error> {
    let properties = property_layout_from_iter(properties, Location::Publish)?;
    let topic_len = publish_topic_len(topic, qos, dup, pkid, properties.alias)?;
    // Validation ensures that a supplied alias occurs exactly once. Adding or
    // removing it can change the width of the Property Length field.
    let alias_len = property_len(PropertyRef::TopicAlias(1))?;
    let topic_body = if properties.alias {
        properties.body - alias_len
    } else {
        properties.body
    };
    let alias_body = topic_body + alias_len;
    let alias_only_len = 2 + len_len(alias_body) + alias_body;
    let topic_and_properties = if topic.is_empty() {
        alias_only_len
    } else {
        let topic_only_len = topic_len + len_len(topic_body) + topic_body;
        topic_only_len.min(alias_only_len)
    };
    let remaining = add(
        topic_and_properties + 2 * usize::from(pkid.is_some()),
        payload_len,
    )?;
    frame_len(remaining)
}

#[inline]
fn publish_len<const VALIDATE_PAYLOAD: bool>(
    v: &PublishRef<'_>,
    property_body: &mut usize,
) -> Result<usize, Error> {
    let properties = match v.properties.0 {
        PropertiesBacking::Slice([property @ PropertyRef::PayloadFormatIndicator(indicator)]) => {
            validate_property_value(*property)?;
            PropertyLayout {
                body: 2,
                alias: false,
                utf8: *indicator == 1,
            }
        }
        _ => property_layout(v.properties, Location::Publish)?,
    };
    if VALIDATE_PAYLOAD {
        validate_payload_format(properties.utf8, v.payload)?;
    }
    *property_body = properties.body;
    publish_remaining_len(v.topic, v.qos, v.dup, v.pkid, v.payload.len(), &properties)
}

#[inline]
fn publish_remaining_len(
    topic: &str,
    qos: QoS,
    dup: bool,
    pkid: Option<u16>,
    payload_len: usize,
    properties: &PropertyLayout,
) -> Result<usize, Error> {
    let topic_len = publish_topic_len(topic, qos, dup, pkid, properties.alias)?;
    add(
        add(
            add(topic_len, if pkid.is_some() { 2 } else { 0 })?,
            properties.wire_len(),
        )?,
        payload_len,
    )
}

#[inline]
fn publish_topic_len(
    topic: &str,
    qos: QoS,
    dup: bool,
    pkid: Option<u16>,
    has_alias: bool,
) -> Result<usize, Error> {
    validate_publish_topic_alias(topic, has_alias)?;
    validate_publish_topic_bytes(topic)?;
    if qos == QoS::AtMostOnce && dup {
        return Err(Error::MalformedPacket);
    }
    match (qos, pkid) {
        (QoS::AtMostOnce, None) => {}
        (QoS::AtLeastOnce | QoS::ExactlyOnce, Some(x)) if x != 0 => {}
        (_, Some(0)) => return Err(Error::PacketIdZero),
        _ => return Err(Error::MalformedPacket),
    }
    bytes_len(topic.as_bytes())
}
fn ack_len(v: &AckRef<'_>, ty: PacketType, property_body: &mut usize) -> Result<usize, Error> {
    if v.pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    valid_ack_reason(ty, v.reason)?;
    if v.reason == 0 && v.properties.omit_when_empty() {
        Ok(2)
    } else {
        add(
            3,
            properties_wire_len(v.properties, Location::PubAck, property_body)?,
        )
    }
}
fn reason_ack_len(
    v: &ReasonAckRef<'_>,
    loc: Location,
    property_body: &mut usize,
) -> Result<usize, Error> {
    let header_len = reason_ack_header_len(v.pkid, v.properties, loc, property_body)?;
    let codes = v.reasons.as_slice();
    validate_reasons(codes, loc)?;
    add(header_len, codes.len())
}

#[inline]
fn reason_ack_header_len(
    pkid: u16,
    properties: PropertiesRef<'_>,
    loc: Location,
    property_body: &mut usize,
) -> Result<usize, Error> {
    if pkid == 0 {
        return Err(Error::PacketIdZero);
    }
    add(2, properties_wire_len(properties, loc, property_body)?)
}

#[cfg(feature = "alloc")]
#[inline]
pub(crate) fn write_owned_reason_ack<T: Copy>(
    pkid: u16,
    loc: Location,
    properties: PropertiesRef<'_>,
    codes: &[T],
    output: &mut bytes::BytesMut,
    max: Option<u32>,
    code: impl Fn(T) -> u8,
) -> Result<usize, Error> {
    let mut property_body = 0;
    let header_len = reason_ack_header_len(pkid, properties, loc, &mut property_body)?;
    if codes.is_empty() {
        return Err(Error::PayloadRequired);
    }
    let remaining = add(header_len, codes.len())?;
    let size = check_outgoing_size(remaining, max)?;
    let end = add(output.len(), size)?;
    let first = match loc {
        Location::SubAck => 0x90,
        Location::UnsubAck => 0xb0,
        _ => unreachable!(),
    };
    write_fixed_header(output, first, remaining)?;
    output.write_u16(pkid)?;
    write_properties(properties, property_body, output)?;
    let start = output.len();
    output.resize(end, 0);
    for (byte, &value) in output[start..].iter_mut().zip(codes) {
        *byte = code(value);
    }
    Ok(size)
}
fn reason_props_len(
    r: u8,
    p: PropertiesRef<'_>,
    loc: Location,
    property_body: &mut usize,
) -> Result<usize, Error> {
    valid_reason(loc, r)?;
    if r == 0 && p.omit_when_empty() {
        Ok(0)
    } else {
        add(1, properties_wire_len(p, loc, property_body)?)
    }
}
fn properties_wire_len(
    p: PropertiesRef<'_>,
    loc: Location,
    property_body: &mut usize,
) -> Result<usize, Error> {
    let layout = property_layout(p, loc)?;
    *property_body = layout.body;
    Ok(layout.wire_len())
}

#[derive(Default)]
struct PropertyLayout {
    body: usize,
    alias: bool,
    utf8: bool,
}

impl PropertyLayout {
    const fn wire_len(&self) -> usize {
        len_len(self.body) + self.body
    }
}

#[inline]
fn property_layout(p: PropertiesRef<'_>, loc: Location) -> Result<PropertyLayout, Error> {
    #[cfg(feature = "alloc")]
    if let PropertiesBacking::Fields(fields) = p.0 {
        return owned_property_layout(fields, loc);
    }
    if p.is_empty() && !matches!(loc, Location::Auth) {
        return Ok(PropertyLayout::default());
    }
    property_layout_from_iter(&p, loc)
}

#[inline]
fn property_layout_from_iter<'a>(
    properties: impl IntoIterator<Item = PropertyRef<'a>>,
    loc: Location,
) -> Result<PropertyLayout, Error> {
    let mut layout = PropertyLayout::default();
    let mut validation = PropertyValidation::default();
    for property in properties {
        validation.push(property, loc)?;
        layout.body = add(layout.body, property_len(property)?)?;
    }
    validation.finish(loc, true)?;
    layout.alias = validation.has(35);
    layout.utf8 = validation.utf8;
    if layout.body > MAX_REMAINING_LENGTH {
        return Err(Error::PayloadTooLong);
    }
    Ok(layout)
}
#[inline]
#[cfg(feature = "alloc")]
fn owned_property_layout(
    fields: &[PropertyField<'_>],
    loc: Location,
) -> Result<PropertyLayout, Error> {
    let mut layout = PropertyLayout::default();
    let mut validation = PropertyValidation::default();
    for field in fields {
        match *field {
            PropertyField::Single(Some(value)) => {
                validation.push(value, loc)?;
                layout.body = add(layout.body, property_len(value)?)?;
            }
            PropertyField::Single(None) => {}
            PropertyField::Users(values) => {
                for (key, value) in values {
                    layout.body = add(layout.body, 1 + add(string_len(key)?, string_len(value)?)?)?;
                }
            }
            PropertyField::SubscriptionIds(ids) => {
                for &id in ids {
                    validate_property_value(PropertyRef::SubscriptionIdentifier(id))?;
                    layout.body = add(layout.body, 1 + len_len(id))?;
                }
            }
        }
    }
    validation.finish(loc, true)?;
    if layout.body > MAX_REMAINING_LENGTH {
        return Err(Error::PayloadTooLong);
    }
    layout.alias = validation.has(35);
    layout.utf8 = validation.utf8;
    Ok(layout)
}

fn property_len(p: PropertyRef<'_>) -> Result<usize, Error> {
    Ok(1 + match p {
        PropertyRef::PayloadFormatIndicator(_)
        | PropertyRef::RequestProblemInformation(_)
        | PropertyRef::RequestResponseInformation(_)
        | PropertyRef::MaximumQos(_)
        | PropertyRef::RetainAvailable(_)
        | PropertyRef::WildcardSubscriptionAvailable(_)
        | PropertyRef::SubscriptionIdentifiersAvailable(_)
        | PropertyRef::SharedSubscriptionAvailable(_) => 1,
        PropertyRef::ServerKeepAlive(_)
        | PropertyRef::ReceiveMaximum(_)
        | PropertyRef::TopicAliasMaximum(_)
        | PropertyRef::TopicAlias(_) => 2,
        PropertyRef::MessageExpiryInterval(_)
        | PropertyRef::SessionExpiryInterval(_)
        | PropertyRef::WillDelayInterval(_)
        | PropertyRef::MaximumPacketSize(_) => 4,
        PropertyRef::SubscriptionIdentifier(v) => len_len(v),
        PropertyRef::ContentType(v)
        | PropertyRef::ResponseTopic(v)
        | PropertyRef::AssignedClientIdentifier(v)
        | PropertyRef::AuthenticationMethod(v)
        | PropertyRef::ResponseInformation(v)
        | PropertyRef::ServerReference(v)
        | PropertyRef::ReasonString(v) => string_len(v)?,
        PropertyRef::CorrelationData(v) | PropertyRef::AuthenticationData(v) => bytes_len(v)?,
        PropertyRef::UserProperty(a, b) => add(string_len(a)?, string_len(b)?)?,
    })
}
#[inline]
fn write_packet(p: &PacketRef<'_>, plan: EncodePlan, w: &mut impl WireWrite) -> Result<(), Error> {
    match p {
        PacketRef::Connect(v) => write_connect(v, plan.property_lengths, w),
        PacketRef::ConnAck(v) => {
            w.write_u8(u8::from(v.session_present))?;
            w.write_u8(v.reason)?;
            write_properties(v.properties, plan.property_lengths.packet, w)
        }
        PacketRef::Publish(v) => write_publish(v, plan.property_lengths.packet, w),
        PacketRef::PubAck(v)
        | PacketRef::PubRec(v)
        | PacketRef::PubRel(v)
        | PacketRef::PubComp(v) => write_ack(v, plan, w),
        PacketRef::Subscribe(v) => write_subscribe(
            v.pkid,
            v.properties,
            plan.property_lengths.packet,
            v.filters.iter(),
            w,
        ),
        PacketRef::SubAck(v) | PacketRef::UnsubAck(v) => {
            w.write_u16(v.pkid)?;
            write_properties(v.properties, plan.property_lengths.packet, w)?;
            w.write_slice(v.reasons.as_slice())?;
            Ok(())
        }
        PacketRef::Unsubscribe(v) => write_unsubscribe(
            v.pkid,
            v.properties,
            plan.property_lengths.packet,
            v.filters.iter(),
            w,
        ),
        PacketRef::PingReq | PacketRef::PingResp => Ok(()),
        PacketRef::Disconnect(v) => write_reason_props(v.reason, v.properties, plan, w),
        PacketRef::Auth(v) => write_reason_props(v.reason, v.properties, plan, w),
    }
}
fn write_connect(
    v: &ConnectRef<'_>,
    lengths: PropertyLengths,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    w.write_slice(&connect_header(
        v.keep_alive,
        v.clean_start,
        v.last_will.map(|will| (will.qos, will.retain)),
        v.auth,
    ))?;
    write_properties(v.properties, lengths.packet, w)?;
    w.write_validated_str(v.client_id)?;
    if let Some(x) = v.last_will {
        write_properties(x.properties, lengths.will, w)?;
        w.write_validated_str(x.topic)?;
        w.write_mqtt_bytes(x.message)?;
    }
    write_connect_auth(v.auth, w)
}

pub(crate) const fn connect_header(
    keep_alive: u16,
    clean_start: bool,
    will: Option<(QoS, bool)>,
    auth: ConnectAuthRef<'_>,
) -> [u8; 10] {
    let mut flags = if clean_start { 2 } else { 0 };
    if let Some((qos, retain)) = will {
        flags |= 4 | (qos as u8) << 3;
        if retain {
            flags |= 0x20;
        }
    }
    flags |= match auth {
        ConnectAuthRef::None => 0,
        ConnectAuthRef::Username { .. } => 0x80,
        ConnectAuthRef::Password { .. } => 0x40,
        ConnectAuthRef::UsernamePassword { .. } => 0xc0,
    };
    let [high, low] = keep_alive.to_be_bytes();
    [0, 4, b'M', b'Q', b'T', b'T', 5, flags, high, low]
}

#[inline]
pub(crate) fn write_connect_auth(
    auth: ConnectAuthRef<'_>,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    match auth {
        ConnectAuthRef::None => {}
        ConnectAuthRef::Username { username } => w.write_validated_str(username)?,
        ConnectAuthRef::Password { password } => w.write_mqtt_bytes(password)?,
        ConnectAuthRef::UsernamePassword { username, password } => {
            w.write_validated_str(username)?;
            w.write_mqtt_bytes(password)?;
        }
    }
    Ok(())
}
fn write_ack(v: &AckRef<'_>, plan: EncodePlan, w: &mut impl WireWrite) -> Result<(), Error> {
    w.write_u16(v.pkid)?;
    if plan.remaining > 2 {
        w.write_u8(v.reason)?;
        write_properties(v.properties, plan.property_lengths.packet, w)?;
    }
    Ok(())
}
fn write_reason_props(
    r: u8,
    p: PropertiesRef<'_>,
    plan: EncodePlan,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    if plan.remaining != 0 {
        w.write_u8(r)?;
    }
    if plan.remaining > 1 {
        write_properties(p, plan.property_lengths.packet, w)?;
    }
    Ok(())
}
#[cfg(feature = "alloc")]
pub(crate) fn write_owned_property_section(
    properties: PropertiesRef<'_>,
    loc: Location,
    output: &mut bytes::BytesMut,
) -> Result<(), Error> {
    let mut validation = PropertyValidation::default();
    let mut body = 0;
    for property in &properties {
        validation.push(property, loc)?;
        body = add(body, property_len(property)?)?;
    }
    validation.finish(loc, false)?;
    crate::transactional_write(output, |output| write_properties(properties, body, output))
}

#[inline]
fn write_properties(
    p: PropertiesRef<'_>,
    body: usize,
    w: &mut impl WireWrite,
) -> Result<(), Error> {
    mqttbytes_core::write_remaining_length(w, body)?;
    if body == 0 {
        return Ok(());
    }
    if let PropertiesBacking::Wire(raw) = p.0 {
        return Ok(w.write_slice(raw)?);
    }
    #[cfg(feature = "alloc")]
    if let PropertiesBacking::Fields(fields) = p.0 {
        for field in fields {
            match *field {
                PropertyField::Single(Some(property)) => write_property(property, w)?,
                PropertyField::Single(None) => {}
                PropertyField::Users(values) => {
                    for (key, value) in values {
                        w.write_u8(38)?;
                        w.write_validated_str(key)?;
                        w.write_validated_str(value)?;
                    }
                }
                PropertyField::SubscriptionIds(ids) => {
                    for &id in ids {
                        w.write_u8(11)?;
                        mqttbytes_core::write_remaining_length(w, id)?;
                    }
                }
            }
        }
        return Ok(());
    }
    for x in &p {
        write_property(x, w)?;
    }
    Ok(())
}
#[inline]
fn write_property(p: PropertyRef<'_>, w: &mut impl WireWrite) -> Result<(), Error> {
    w.write_u8(p.id())?;
    match p {
        PropertyRef::PayloadFormatIndicator(v)
        | PropertyRef::RequestProblemInformation(v)
        | PropertyRef::RequestResponseInformation(v)
        | PropertyRef::MaximumQos(v)
        | PropertyRef::RetainAvailable(v)
        | PropertyRef::WildcardSubscriptionAvailable(v)
        | PropertyRef::SubscriptionIdentifiersAvailable(v)
        | PropertyRef::SharedSubscriptionAvailable(v) => w.write_u8(v)?,
        PropertyRef::ServerKeepAlive(v)
        | PropertyRef::ReceiveMaximum(v)
        | PropertyRef::TopicAliasMaximum(v)
        | PropertyRef::TopicAlias(v) => w.write_u16(v)?,
        PropertyRef::MessageExpiryInterval(v)
        | PropertyRef::SessionExpiryInterval(v)
        | PropertyRef::WillDelayInterval(v)
        | PropertyRef::MaximumPacketSize(v) => w.write_u32(v)?,
        PropertyRef::SubscriptionIdentifier(v) => {
            mqttbytes_core::write_remaining_length(w, v)?;
        }
        PropertyRef::ContentType(v)
        | PropertyRef::ResponseTopic(v)
        | PropertyRef::AssignedClientIdentifier(v)
        | PropertyRef::AuthenticationMethod(v)
        | PropertyRef::ResponseInformation(v)
        | PropertyRef::ServerReference(v)
        | PropertyRef::ReasonString(v) => w.write_validated_str(v)?,
        PropertyRef::CorrelationData(v) | PropertyRef::AuthenticationData(v) => {
            w.write_mqtt_bytes(v)?;
        }
        PropertyRef::UserProperty(a, b) => {
            w.write_validated_str(a)?;
            w.write_validated_str(b)?;
        }
    }
    Ok(())
}
