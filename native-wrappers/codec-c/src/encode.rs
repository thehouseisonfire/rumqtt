#[allow(
    clippy::wildcard_imports,
    reason = "Shared C ABI types and wire constants"
)]
use super::*;
use mqttbytes_core::{QoS, qos};

fn level(q: u8) -> Result<QoS> {
    qos(q).ok_or(MqttResult::error(MQTTBYTES_INVALID_QOS))
}

pub fn text(bytes: &[u8]) -> Result<&str> {
    if bytes.is_empty() {
        return Ok("");
    }
    str::from_utf8(bytes).map_err(|_| BAD_UTF8)
}

pub unsafe fn short<'a>(s: MqttBytes) -> Result<&'a [u8]> {
    if s.len > usize::from(u16::MAX) {
        return Err(BAD_LENGTH);
    }
    unsafe { array(s.data, s.len) }
}

fn check_shape(f: &MqttFields) -> Result<()> {
    if !matches!(f.version, 4 | 5) {
        return Err(BAD_VERSION);
    }
    if [
        f.property_count,
        f.will_property_count,
        f.filter_count,
        f.reasons.len,
    ]
    .into_iter()
    .any(|n| n > MQTTBYTES_MAX_ITEMS)
    {
        return Err(LIMIT);
    }
    if f.payload.len > MAX_REMAINING_LENGTH {
        return Err(BAD_LENGTH);
    }
    if [
        f.session_present,
        f.clean_start,
        f.will_retain,
        f.dup,
        f.retain,
    ]
    .into_iter()
    .any(|b| b > 1)
    {
        return Err(INVALID);
    }
    if (f.version == 4 || matches!(f.kind, MQTTBYTES_PINGREQ | MQTTBYTES_PINGRESP))
        && (f.property_count != 0 || f.will_property_count != 0)
    {
        return Err(BAD_PROPERTY);
    }
    if f.kind != MQTTBYTES_CONNECT
        && (f.keep_alive != 0
            || f.clean_start != 0
            || f.client_id.len != 0
            || !f.username.data.is_null()
            || !f.password.data.is_null()
            || !f.will_topic.data.is_null())
    {
        return Err(INVALID);
    }
    if f.will_topic.data.is_null()
        && (f.will_payload.len != 0
            || f.will_qos != 0
            || f.will_retain != 0
            || f.will_property_count != 0)
    {
        return Err(INVALID);
    }
    if f.kind != MQTTBYTES_PUBLISH
        && (f.topic.len != 0 || f.payload.len != 0 || f.dup != 0 || f.retain != 0 || f.qos != 0)
    {
        return Err(INVALID);
    }
    if (f.kind != MQTTBYTES_CONNACK && f.session_present != 0)
        || (!matches!(f.kind, MQTTBYTES_PUBLISH..=MQTTBYTES_UNSUBACK) && f.packet_id != 0)
        || (!matches!(f.kind, MQTTBYTES_SUBSCRIBE | MQTTBYTES_UNSUBSCRIBE) && f.filter_count != 0)
        || (!(f.kind == MQTTBYTES_SUBACK || (f.version == 5 && f.kind == MQTTBYTES_UNSUBACK))
            && f.reasons.len != 0)
    {
        return Err(INVALID);
    }
    if f.reason != 0
        && f.kind != MQTTBYTES_CONNACK
        && !(f.version == 5
            && matches!(
                f.kind,
                MQTTBYTES_PUBACK..=MQTTBYTES_PUBCOMP | MQTTBYTES_DISCONNECT | MQTTBYTES_AUTH
            ))
    {
        return Err(BAD_REASON);
    }
    Ok(())
}

// Borrow all variable-width data through the call. Only repeated descriptors
// need translation into native arrays. No vector allocates on a plain PUBLISH.
#[derive(Default)]
struct Prepared<'a> {
    client_id: &'a str,
    username: Option<&'a str>,
    password: Option<&'a [u8]>,
    will_topic: Option<&'a str>,
    will_payload: &'a [u8],
    topic: &'a str,
    payload: &'a [u8],
    properties: Vec<v5::PropertyRef<'a>>,
    will: Vec<v5::PropertyRef<'a>>,
    filters4: Vec<v4::SubscribeFilterRef<'a>>,
    filters5: Vec<v5::SubscribeFilterRef<'a>>,
    topics: Vec<&'a str>,
    codes: Vec<v4::SubscribeReasonCodeRef>,
    reasons: &'a [u8],
}

impl<'a> Prepared<'a> {
    unsafe fn read(f: &'a MqttFields) -> Result<Self> {
        check_shape(f)?;
        // SAFETY: the C input contract covers the entire tree through the call.
        // Count and byte limits are checked before creating slices.
        let mut p = unsafe {
            let username = text(short(f.username)?)?;
            let password = short(f.password)?;
            let will_topic = text(short(f.will_topic)?)?;
            let properties = array(f.properties, f.property_count)?;
            let will = array(f.will_properties, f.will_property_count)?;
            Self {
                client_id: text(short(f.client_id)?)?,
                username: (!f.username.data.is_null()).then_some(username),
                password: (!f.password.data.is_null()).then_some(password),
                will_topic: (!f.will_topic.data.is_null()).then_some(will_topic),
                will_payload: short(f.will_payload)?,
                topic: text(short(f.topic)?)?,
                payload: array(f.payload.data, f.payload.len)?,
                reasons: array(f.reasons.data, f.reasons.len)?,
                properties: properties.iter().map(|v| v.read()).collect::<Result<_>>()?,
                will: will.iter().map(|v| v.read()).collect::<Result<_>>()?,
                ..Self::default()
            }
        };
        for filter in unsafe { array(f.filters, f.filter_count) }? {
            let path = text(unsafe { short(filter.path) }?)?;
            if filter.no_local > 1
                || filter.retain_as_published > 1
                || ((f.version == 4 || f.kind == MQTTBYTES_UNSUBSCRIBE)
                    && (filter.no_local != 0
                        || filter.retain_as_published != 0
                        || filter.retain_handling != 0))
            {
                return Err(INVALID);
            }
            if f.kind == MQTTBYTES_UNSUBSCRIBE {
                if filter.qos != 0 {
                    return Err(INVALID);
                }
                p.topics.push(path);
            } else if f.version == 4 {
                p.filters4.push(v4::SubscribeFilterRef {
                    path,
                    qos: level(filter.qos)?,
                });
            } else {
                p.filters5.push(v5::SubscribeFilterRef {
                    path,
                    qos: level(filter.qos)?,
                    nolocal: filter.no_local != 0,
                    preserve_retain: filter.retain_as_published != 0,
                    retain_forward_rule: filter.retain_handling,
                });
            }
        }
        if f.version == 4 {
            use v4::SubscribeReasonCodeRef as Code;
            for &reason in p.reasons {
                p.codes.push(match reason {
                    0..=2 => Code::Success(level(reason)?),
                    128 => Code::Failure,
                    _ => return Err(BAD_REASON),
                });
            }
        }
        Ok(p)
    }

    fn packet4(&self, f: &MqttFields) -> Result<v4::PacketRef<'_>> {
        use v4::{ConnectAuthRef as Auth, ConnectReturnCodeRef as Code, PacketRef as P};
        let pkid = f.packet_id;
        let ack = v4::PacketIdRef { pkid };
        Ok(match f.kind {
            MQTTBYTES_CONNECT => P::Connect(v4::ConnectRef {
                keep_alive: f.keep_alive,
                client_id: self.client_id,
                clean_session: f.clean_start != 0,
                auth: match (self.username, self.password) {
                    (None, None) => Auth::None,
                    (Some(username), None) => Auth::Username { username },
                    (Some(username), Some(password)) => {
                        Auth::UsernamePassword { username, password }
                    }
                    (None, Some(_)) => return Err(INVALID),
                },
                last_will: match self.will_topic {
                    None => None,
                    Some(topic) => Some(v4::LastWillRef {
                        topic,
                        message: self.will_payload,
                        qos: level(f.will_qos)?,
                        retain: f.will_retain != 0,
                    }),
                },
            }),
            MQTTBYTES_CONNACK => P::ConnAck(v4::ConnAckRef {
                session_present: f.session_present != 0,
                code: match f.reason {
                    0 => Code::Success,
                    1 => Code::RefusedProtocolVersion,
                    2 => Code::BadClientId,
                    3 => Code::ServiceUnavailable,
                    4 => Code::BadUserNamePassword,
                    5 => Code::NotAuthorized,
                    _ => return Err(BAD_REASON),
                },
            }),
            MQTTBYTES_PUBLISH => P::Publish(v4::PublishRef {
                dup: f.dup != 0,
                qos: level(f.qos)?,
                retain: f.retain != 0,
                topic: self.topic,
                pkid: (pkid != 0).then_some(pkid),
                payload: self.payload,
            }),
            MQTTBYTES_PUBACK => P::PubAck(ack),
            MQTTBYTES_PUBREC => P::PubRec(ack),
            MQTTBYTES_PUBREL => P::PubRel(ack),
            MQTTBYTES_PUBCOMP => P::PubComp(ack),
            MQTTBYTES_SUBSCRIBE => P::Subscribe(v4::SubscribeRef {
                pkid,
                filters: v4::SubscribeFiltersRef::from_slice(&self.filters4),
            }),
            MQTTBYTES_SUBACK => P::SubAck(v4::SubAckRef {
                pkid,
                return_codes: v4::SubscribeReasonsRef::from_slice(&self.codes),
            }),
            MQTTBYTES_UNSUBSCRIBE => P::Unsubscribe(v4::UnsubscribeRef {
                pkid,
                topics: v4::TopicFiltersRef::from_slice(&self.topics),
            }),
            MQTTBYTES_UNSUBACK => P::UnsubAck(ack),
            MQTTBYTES_PINGREQ => P::PingReq,
            MQTTBYTES_PINGRESP => P::PingResp,
            MQTTBYTES_DISCONNECT => P::Disconnect,
            _ => return Err(INVALID),
        })
    }

    fn packet5(&self, f: &MqttFields) -> Result<v5::PacketRef<'_>> {
        use v5::{ConnectAuthRef as Auth, PacketRef as P};
        let pkid = f.packet_id;
        let reason = f.reason;
        let properties = v5::PropertiesRef::from_slice(&self.properties);
        let ack = v5::AckRef {
            pkid,
            reason,
            properties,
        };
        let reasons = v5::ReasonAckRef {
            pkid,
            properties,
            reasons: v5::ReasonCodesRef::from_slice(self.reasons),
        };
        Ok(match f.kind {
            MQTTBYTES_CONNECT => P::Connect(v5::ConnectRef {
                keep_alive: f.keep_alive,
                client_id: self.client_id,
                clean_start: f.clean_start != 0,
                properties,
                auth: match (self.username, self.password) {
                    (None, None) => Auth::None,
                    (Some(username), None) => Auth::Username { username },
                    (None, Some(password)) => Auth::Password { password },
                    (Some(username), Some(password)) => {
                        Auth::UsernamePassword { username, password }
                    }
                },
                last_will: match self.will_topic {
                    None => None,
                    Some(topic) => Some(v5::LastWillRef {
                        topic,
                        message: self.will_payload,
                        qos: level(f.will_qos)?,
                        retain: f.will_retain != 0,
                        properties: v5::PropertiesRef::from_slice(&self.will),
                    }),
                },
            }),
            MQTTBYTES_CONNACK => P::ConnAck(v5::ConnAckRef {
                session_present: f.session_present != 0,
                reason,
                properties,
            }),
            MQTTBYTES_PUBLISH => P::Publish(v5::PublishRef {
                dup: f.dup != 0,
                qos: level(f.qos)?,
                retain: f.retain != 0,
                topic: self.topic,
                pkid: (pkid != 0).then_some(pkid),
                payload: self.payload,
                properties,
            }),
            MQTTBYTES_PUBACK => P::PubAck(ack),
            MQTTBYTES_PUBREC => P::PubRec(ack),
            MQTTBYTES_PUBREL => P::PubRel(ack),
            MQTTBYTES_PUBCOMP => P::PubComp(ack),
            MQTTBYTES_SUBSCRIBE => P::Subscribe(v5::SubscribeRef {
                pkid,
                properties,
                filters: v5::SubscribeFiltersRef::from_slice(&self.filters5),
            }),
            MQTTBYTES_SUBACK => P::SubAck(reasons),
            MQTTBYTES_UNSUBSCRIBE => P::Unsubscribe(v5::UnsubscribeRef {
                pkid,
                properties,
                filters: v5::TopicFiltersRef::from_slice(&self.topics),
            }),
            MQTTBYTES_UNSUBACK => P::UnsubAck(reasons),
            MQTTBYTES_PINGREQ => P::PingReq,
            MQTTBYTES_PINGRESP => P::PingResp,
            MQTTBYTES_DISCONNECT => P::Disconnect(v5::DisconnectRef { reason, properties }),
            MQTTBYTES_AUTH => P::Auth(v5::AuthRef { reason, properties }),
            _ => return Err(INVALID),
        })
    }
}

enum Native<'a> {
    V4(v4::PacketRef<'a>),
    V5(v5::PacketRef<'a>),
}

impl Native<'_> {
    fn len(&self) -> Result<usize> {
        Ok(match self {
            Self::V4(packet) => packet.encoded_len()?,
            Self::V5(packet) => packet.encoded_len()?,
        })
    }

    fn encode(&self, out: &mut [u8]) -> Result<usize> {
        Ok(match self {
            Self::V4(packet) => packet.encode(out)?,
            Self::V5(packet) => packet.encode(out)?,
        })
    }
}

unsafe fn with_packet<T>(
    fields: *const MqttFields,
    action: impl FnOnce(u8, Native<'_>) -> Result<T>,
) -> Result<T> {
    let f = unsafe { fields.as_ref() }.ok_or(INVALID)?;
    let prepared = unsafe { Prepared::read(f) }?;
    let packet = if f.version == 4 {
        Native::V4(prepared.packet4(f)?)
    } else {
        Native::V5(prepared.packet5(f)?)
    };
    action(f.version, packet)
}

pub unsafe fn run(fields: *const MqttFields, out: Option<&mut [u8]>) -> Result<usize> {
    unsafe {
        with_packet(fields, |_, packet| {
            out.map_or_else(|| packet.len(), |dst| packet.encode(dst))
        })
    }
}

pub unsafe fn build(fields: *const MqttFields) -> Result<MqttPacket> {
    let (version, wire) = unsafe {
        with_packet(fields, |version, packet| {
            let mut wire = vec![0; packet.len()?];
            packet.encode(&mut wire)?;
            Ok((version, wire))
        })
    }?;
    MqttPacket::parse(version, wire)
}
