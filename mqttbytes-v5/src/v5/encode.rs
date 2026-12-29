use super::{
    Auth, ConnAck, Disconnect, Error, PubAck, PubComp, PubRec, PubRel, Publish, SubAck, Subscribe,
    UnsubAck, Unsubscribe,
};
use crate::borrowed::{
    AckRef, AuthRef, DisconnectRef, PacketRef, PropertiesRef, PropertyField, PropertyRef,
    PublishRef,
};
use bytes::BytesMut;

mod handshake;
pub(super) use handshake::{connack_properties, connect, connect_properties, will_properties};

// Keep the order produced by the owned packet writers. The array contains one
// descriptor per model field, including a single descriptor for each repeated
// field, so its size is independent of the number of values.
macro_rules! fields {
    (publish, $p:ident) => {
        [
            PropertyField::Single(
                $p.payload_format_indicator
                    .map(PropertyRef::PayloadFormatIndicator),
            ),
            PropertyField::Single(
                $p.message_expiry_interval
                    .map(PropertyRef::MessageExpiryInterval),
            ),
            PropertyField::Single($p.topic_alias.map(PropertyRef::TopicAlias)),
            PropertyField::Single($p.response_topic.as_deref().map(PropertyRef::ResponseTopic)),
            PropertyField::Single(
                $p.correlation_data
                    .as_deref()
                    .map(PropertyRef::CorrelationData),
            ),
            PropertyField::Users(&$p.user_properties),
            PropertyField::SubscriptionIds(&$p.subscription_identifiers),
            PropertyField::Single($p.content_type.as_deref().map(PropertyRef::ContentType)),
        ]
    };
    (disconnect, $p:ident) => {
        [
            PropertyField::Single(
                $p.session_expiry_interval
                    .map(PropertyRef::SessionExpiryInterval),
            ),
            PropertyField::Single($p.reason_string.as_deref().map(PropertyRef::ReasonString)),
            PropertyField::Users(&$p.user_properties),
            PropertyField::Single(
                $p.server_reference
                    .as_deref()
                    .map(PropertyRef::ServerReference),
            ),
        ]
    };
    (auth, $p:ident) => {
        [
            PropertyField::Single($p.method.as_deref().map(PropertyRef::AuthenticationMethod)),
            PropertyField::Single($p.data.as_deref().map(PropertyRef::AuthenticationData)),
            PropertyField::Single($p.reason.as_deref().map(PropertyRef::ReasonString)),
            PropertyField::Users(&$p.user_properties),
        ]
    };
    (subscribe, $p:ident) => {
        [
            PropertyField::Single($p.id.map(PropertyRef::SubscriptionIdentifier)),
            PropertyField::Users(&$p.user_properties),
        ]
    };
    (unsubscribe, $p:ident) => {
        [PropertyField::Users(&$p.user_properties)]
    };
    (ack, $p:ident) => {
        [
            PropertyField::Single($p.reason_string.as_deref().map(PropertyRef::ReasonString)),
            PropertyField::Users(&$p.user_properties),
        ]
    };
}

macro_rules! properties {
    ($storage:ident, $kind:ident, $value:expr) => {
        if let Some(properties) = $value {
            $storage = fields!($kind, properties);
            PropertiesRef::from_fields(&$storage)
        } else {
            PropertiesRef::empty()
        }
    };
}

pub(super) trait Encode {
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error>;
}

impl Encode for Publish {
    #[inline]
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        self.with_wire_view(|view| crate::borrowed::write_owned_publish(view, output, max))
    }
}

impl Publish {
    #[inline]
    pub(super) fn with_wire_view(
        &self,
        use_view: impl FnOnce(&PublishRef<'_>) -> Result<usize, Error>,
    ) -> Result<usize, Error> {
        let fields;
        let format;
        let properties = match self.properties.as_ref() {
            // Use a single property view when there are no other fields to walk.
            Some(super::PublishProperties {
                payload_format_indicator: Some(indicator),
                message_expiry_interval: None,
                topic_alias: None,
                response_topic: None,
                correlation_data: None,
                user_properties,
                subscription_identifiers,
                content_type: None,
            }) if user_properties.is_empty() && subscription_identifiers.is_empty() => {
                format = [PropertyRef::PayloadFormatIndicator(*indicator)];
                PropertiesRef::from_slice(&format)
            }
            properties => properties!(fields, publish, properties),
        };
        let view = PublishRef {
            dup: self.dup,
            qos: self.qos,
            retain: self.retain,
            topic: core::str::from_utf8(&self.topic)
                .map_err(|source| Error::TopicNotUtf8 { source })?,
            pkid: (self.qos != crate::QoS::AtMostOnce).then_some(self.pkid),
            payload: &self.payload,
            properties,
        };
        use_view(&view).map_err(super::map_borrowed_error)
    }
}

impl Encode for ConnAck {
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        handshake::connack(self, output, max)
    }
}

macro_rules! acknowledgements {
    ($($packet:ident => $header:literal),+ $(,)?) => {$(
        impl Encode for $packet {
            #[inline]
            fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
                if self.reason as u8 == 0 && self.properties.is_none() {
                    if self.pkid == 0 {
                        return Err(Error::PacketIdZero);
                    }
                    if let Some(max) = max && max < 4 {
                        return Err(Error::OutgoingPacketTooLarge { pkt_size: 4, max });
                    }
                    let [high, low] = self.pkid.to_be_bytes();
                    output.extend_from_slice(&[$header, 2, high, low]);
                    return Ok(4);
                }
                let fields;
                PacketRef::$packet(AckRef {
                    pkid: self.pkid,
                    reason: self.reason as u8,
                    properties: properties!(fields, ack, self.properties.as_ref()),
                }).write_owned(output, max)
            }
        }
    )+};
}
acknowledgements!(PubAck => 0x40, PubRec => 0x50, PubRel => 0x62, PubComp => 0x70);

macro_rules! reason_lists {
    ($($packet:ident, $reasons:ident, $module:ident),+ $(,)?) => {$(
        impl Encode for $packet {
            #[inline]
            fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
                let fields;
                crate::borrowed::write_owned_reason_ack(
                    self.pkid,
                    crate::borrowed::Location::$packet,
                    properties!(fields, ack, self.properties.as_ref()),
                    &self.$reasons,
                    output,
                    max,
                    super::$module::code,
                )
            }
        }
    )+};
}
reason_lists!(SubAck, return_codes, suback, UnsubAck, reasons, unsuback);

impl Encode for Subscribe {
    #[inline]
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        let fields;
        crate::borrowed::write_owned_subscribe(
            self.pkid,
            properties!(fields, subscribe, self.properties.as_ref()),
            &self.filters,
            output,
            max,
        )
    }
}

impl Encode for Unsubscribe {
    #[inline]
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        let fields;
        crate::borrowed::write_owned_unsubscribe(
            self.pkid,
            properties!(fields, unsubscribe, self.properties.as_ref()),
            &self.filters,
            output,
            max,
        )
    }
}

impl Encode for Disconnect {
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        let fields;
        PacketRef::Disconnect(DisconnectRef {
            reason: self.reason_code as u8,
            properties: properties!(fields, disconnect, self.properties.as_ref()),
        })
        .write_owned(output, max)
    }
}

impl Encode for Auth {
    fn encode(&self, output: &mut BytesMut, max: Option<u32>) -> Result<usize, Error> {
        if self.is_compact_success() {
            let size = crate::borrowed::check_outgoing_size(0, max)?;
            output.extend_from_slice(&[0xf0, 0]);
            return Ok(size);
        }
        let fields;
        PacketRef::Auth(AuthRef {
            reason: self.code.wire_code(),
            properties: properties!(fields, auth, self.properties.as_ref()),
        })
        .write_owned(output, max)
    }
}

pub(super) fn auth_properties(
    value: &super::AuthProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(auth, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::Auth,
        out,
    )
}

pub(super) fn puback_properties(
    value: &super::PubAckProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::PubAck,
        out,
    )
}

pub(super) fn pubrec_properties(
    value: &super::PubRecProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::PubAck,
        out,
    )
}

pub(super) fn pubrel_properties(
    value: &super::PubRelProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::PubAck,
        out,
    )
}

pub(super) fn pubcomp_properties(
    value: &super::PubCompProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::PubAck,
        out,
    )
}

pub(super) fn publish_properties(
    value: &super::PublishProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(publish, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::Publish,
        out,
    )
    .map_err(super::map_borrowed_error)
}

pub(super) fn suback_properties(
    value: &super::SubAckProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::SubAck,
        out,
    )
}

pub(super) fn subscribe_properties(
    value: &super::SubscribeProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(subscribe, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::Subscribe,
        out,
    )
}

pub(super) fn unsubscribe_properties(
    value: &super::UnsubscribeProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(unsubscribe, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::Unsubscribe,
        out,
    )
}

pub(super) fn unsuback_properties(
    value: &super::UnsubAckProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let fields = fields!(ack, value);
    crate::borrowed::write_owned_property_section(
        PropertiesRef::from_fields(&fields),
        crate::borrowed::Location::UnsubAck,
        out,
    )
}
