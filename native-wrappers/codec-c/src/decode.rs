#[allow(
    clippy::wildcard_imports,
    reason = "Shared C ABI types and wire constants"
)]
use super::*;

// Only metadata for repeated fields needs separate storage. All binary and
// UTF-8 pointers borrow the validated frame, including present empty strings.
#[derive(Default)]
pub struct View {
    pub fields: MqttFields,
    properties: Vec<MqttProperty>,
    will: Vec<MqttProperty>,
    filters: Vec<MqttFilter>,
    reasons: Vec<u8>,
}

fn collect<T>(values: impl Iterator<Item = T>) -> Result<Vec<T>> {
    let result: Vec<_> = values.take(MQTTBYTES_MAX_ITEMS + 1).collect();
    if result.len() > MQTTBYTES_MAX_ITEMS {
        Err(LIMIT)
    } else {
        Ok(result)
    }
}

fn properties(values: v5::PropertiesRef<'_>) -> Result<Vec<MqttProperty>> {
    let mut props = Vec::new();
    for v in &values {
        if props.len() == MQTTBYTES_MAX_ITEMS {
            return Err(LIMIT);
        }
        props.push(v.try_into()?);
    }
    Ok(props)
}

impl View {
    pub fn parse(version: u8, wire: &[u8]) -> Result<Self> {
        let mut view = Self::default();
        view.fields.version = version;
        match version {
            4 => view.read_v4(v4::decode(wire, MAX_REMAINING_LENGTH)?.0)?,
            5 => view.read_v5(v5::decode(wire, None)?.0)?,
            _ => return Err(BAD_VERSION),
        }
        // Publish array pointers only after their backing vectors are final.
        let f = &mut view.fields;
        if !view.properties.is_empty() {
            f.properties = view.properties.as_ptr();
            f.property_count = view.properties.len();
        }
        if !view.will.is_empty() {
            f.will_properties = view.will.as_ptr();
            f.will_property_count = view.will.len();
        }
        if !view.filters.is_empty() {
            f.filters = view.filters.as_ptr();
            f.filter_count = view.filters.len();
        }
        if !view.reasons.is_empty() {
            f.reasons = view.reasons.as_slice().into();
        }
        Ok(view)
    }

    fn read_v4(&mut self, packet: v4::PacketRef<'_>) -> Result<()> {
        use v4::{ConnectAuthRef as Auth, PacketRef as P, SubscribeReasonCodeRef as Code};
        let f = &mut self.fields;
        f.kind = packet.packet_type() as u8;
        match packet {
            P::Connect(v) => {
                f.keep_alive = v.keep_alive;
                f.clean_start = v.clean_session.into();
                f.client_id = v.client_id.into();
                if let Some(w) = v.last_will {
                    f.will_topic = w.topic.into();
                    f.will_payload = w.message.into();
                    f.will_qos = w.qos as u8;
                    f.will_retain = w.retain.into();
                }
                match v.auth {
                    Auth::None => {}
                    Auth::Username { username } => f.username = username.into(),
                    Auth::UsernamePassword { username, password } => {
                        f.username = username.into();
                        f.password = password.into();
                    }
                }
            }
            P::ConnAck(v) => {
                f.reason = v.code as u8;
                f.session_present = v.session_present.into();
            }
            P::Publish(v) => {
                f.dup = v.dup.into();
                f.qos = v.qos as u8;
                f.retain = v.retain.into();
                f.topic = v.topic.into();
                f.packet_id = v.pkid.unwrap_or_default();
                f.payload = v.payload.into();
            }
            P::PubAck(v) | P::PubRec(v) | P::PubRel(v) | P::PubComp(v) | P::UnsubAck(v) => {
                f.packet_id = v.pkid;
            }
            P::Subscribe(v) => {
                f.packet_id = v.pkid;
                self.filters = collect(v.filters.iter().map(|filter| MqttFilter {
                    path: filter.path.into(),
                    qos: filter.qos as u8,
                    ..MqttFilter::default()
                }))?;
            }
            P::SubAck(v) => {
                f.packet_id = v.pkid;
                self.reasons = collect(v.return_codes.iter().map(|code| match code {
                    Code::Success(q) => q as u8,
                    Code::Failure => 128,
                }))?;
            }
            P::Unsubscribe(v) => {
                f.packet_id = v.pkid;
                self.filters = collect(v.topics.iter().map(|path| MqttFilter {
                    path: path.into(),
                    ..MqttFilter::default()
                }))?;
            }
            P::PingReq | P::PingResp | P::Disconnect => {}
        }
        Ok(())
    }

    fn read_v5(&mut self, packet: v5::PacketRef<'_>) -> Result<()> {
        use v5::{ConnectAuthRef as Auth, PacketRef as P};
        let f = &mut self.fields;
        f.kind = packet.packet_type() as u8;
        let props = match packet {
            P::Connect(v) => {
                f.keep_alive = v.keep_alive;
                f.clean_start = v.clean_start.into();
                f.client_id = v.client_id.into();
                if let Some(w) = v.last_will {
                    f.will_topic = w.topic.into();
                    f.will_payload = w.message.into();
                    f.will_qos = w.qos as u8;
                    f.will_retain = w.retain.into();
                    self.will = properties(w.properties)?;
                }
                match v.auth {
                    Auth::None => {}
                    Auth::Username { username } => f.username = username.into(),
                    Auth::Password { password } => f.password = password.into(),
                    Auth::UsernamePassword { username, password } => {
                        f.username = username.into();
                        f.password = password.into();
                    }
                }
                v.properties
            }
            P::ConnAck(v) => {
                f.reason = v.reason;
                f.session_present = v.session_present.into();
                v.properties
            }
            P::Publish(v) => {
                f.dup = v.dup.into();
                f.qos = v.qos as u8;
                f.retain = v.retain.into();
                f.topic = v.topic.into();
                f.packet_id = v.pkid.unwrap_or_default();
                f.payload = v.payload.into();
                v.properties
            }
            P::PubAck(v) | P::PubRec(v) | P::PubRel(v) | P::PubComp(v) => {
                f.packet_id = v.pkid;
                f.reason = v.reason;
                v.properties
            }
            P::Subscribe(v) => {
                f.packet_id = v.pkid;
                self.filters = collect(v.filters.iter().map(|filter| MqttFilter {
                    path: filter.path.into(),
                    qos: filter.qos as u8,
                    no_local: filter.nolocal.into(),
                    retain_as_published: filter.preserve_retain.into(),
                    retain_handling: filter.retain_forward_rule,
                }))?;
                v.properties
            }
            P::SubAck(v) | P::UnsubAck(v) => {
                f.packet_id = v.pkid;
                self.reasons = collect(v.reasons.iter())?;
                v.properties
            }
            P::Unsubscribe(v) => {
                f.packet_id = v.pkid;
                self.filters = collect(v.filters.iter().map(|path| MqttFilter {
                    path: path.into(),
                    ..MqttFilter::default()
                }))?;
                v.properties
            }
            P::Disconnect(v) => {
                f.reason = v.reason;
                v.properties
            }
            P::Auth(v) => {
                f.reason = v.reason;
                v.properties
            }
            P::PingReq | P::PingResp => return Ok(()),
        };
        self.properties = properties(props)?;
        Ok(())
    }
}
