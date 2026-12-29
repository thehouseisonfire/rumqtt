use crate::Error;
use crate::borrowed::{
    ConnectAuthRef, PropertyRef, bytes_len, check_outgoing_size, connect_auth_len, connect_header,
    string_len, validate_property_value, validate_will_content, write_connect_auth,
};
use crate::v5::{
    ConnAck, ConnAckProperties, Connect, ConnectAuth, ConnectProperties, ConnectReturnCode,
    LastWill, LastWillProperties,
};
use bytes::BytesMut;
use mqttbytes_core::cursor::{WireWrite, write_fixed_header};
use mqttbytes_core::primitives::{MAX_REMAINING_LENGTH, len_len};
use mqttbytes_core::{checked_add, write_remaining_length};

macro_rules! property_size {
    ($value:ident, byte) => {
        2
    };
    ($value:ident, short) => {
        3
    };
    ($value:ident, long) => {
        5
    };
    ($value:ident, string) => {
        1 + string_len($value)?
    };
    ($value:ident, binary) => {
        1 + bytes_len($value)?
    };
}

macro_rules! write_property {
    ($output:ident, $id:ident, $value:ident, byte) => {
        $output.extend_from_slice(&[$id, $value]);
    };
    ($output:ident, $id:ident, $value:ident, short) => {
        let [a, b] = $value.to_be_bytes();
        $output.extend_from_slice(&[$id, a, b]);
    };
    ($output:ident, $id:ident, $value:ident, long) => {
        let [a, b, c, d] = $value.to_be_bytes();
        $output.extend_from_slice(&[$id, a, b, c, d]);
    };
    ($output:ident, $id:ident, $value:ident, string) => {
        $output.write_u8($id)?;
        $output.write_validated_str($value)?;
    };
    ($output:ident, $id:ident, $value:ident, binary) => {
        $output.write_u8($id)?;
        $output.write_mqtt_bytes($value)?;
    };
}

// Typed fields determine property placement and cardinality. Use the same
// field order for preflight and emission, and validate the values separately
// from the structural checks needed for a caller-assembled list of properties.
macro_rules! handshake_fields {
    ($ty:ty, $len:ident, $write:ident, $p:ident; $(
        $kind:ident $Variant:ident($option:expr)
    ),* $(,)?) => {
        #[inline]
        fn $len($p: &$ty) -> Result<usize, Error> {
            let mut body = 0;
            $(handshake_fields!(@size body, $kind $Variant($option));)*
            if body > MAX_REMAINING_LENGTH {
                return Err(Error::PayloadTooLong);
            }
            Ok(body)
        }

        #[inline]
        fn $write($p: &$ty, output: &mut BytesMut) -> Result<(), Error> {
            $(handshake_fields!(@write output, $kind $Variant($option));)*
            Ok(())
        }
    };
    (@size $body:ident, users $Variant:ident($values:expr)) => {
        for (key, value) in $values {
            $body = checked_add($body, 1 + string_len(key)? + string_len(value)?)?;
        }
    };
    (@size $body:ident, $kind:ident $Variant:ident($option:expr)) => {
        if let Some(value) = $option {
            validate_property_value(PropertyRef::$Variant(value))?;
            $body = checked_add($body, property_size!(value, $kind))?;
        }
    };
    (@write $output:ident, users $Variant:ident($values:expr)) => {
        for (key, value) in $values {
            $output.write_u8(PropertyRef::$Variant(key, value).id())?;
            $output.write_validated_str(key)?;
            $output.write_validated_str(value)?;
        }
    };
    (@write $output:ident, $kind:ident $Variant:ident($option:expr)) => {
        if let Some(value) = $option {
            let id = PropertyRef::$Variant(value).id();
            write_property!($output, id, value, $kind);
        }
    };
}

handshake_fields!(ConnectProperties, connect_body_len, write_connect_fields, p;
    long SessionExpiryInterval(p.session_expiry_interval),
    short ReceiveMaximum(p.receive_maximum),
    long MaximumPacketSize(p.max_packet_size),
    short TopicAliasMaximum(p.topic_alias_max),
    byte RequestResponseInformation(p.request_response_info),
    byte RequestProblemInformation(p.request_problem_info),
    users UserProperty(&p.user_properties),
    string AuthenticationMethod(p.authentication_method.as_deref()),
    binary AuthenticationData(p.authentication_data.as_deref()),
);

handshake_fields!(LastWillProperties, will_body_len, write_will_fields, p;
    long WillDelayInterval(p.delay_interval),
    byte PayloadFormatIndicator(p.payload_format_indicator),
    long MessageExpiryInterval(p.message_expiry_interval),
    string ContentType(p.content_type.as_deref()),
    string ResponseTopic(p.response_topic.as_deref()),
    binary CorrelationData(p.correlation_data.as_deref()),
    users UserProperty(&p.user_properties),
);

handshake_fields!(ConnAckProperties, connack_body_len, write_connack_fields, p;
    long SessionExpiryInterval(p.session_expiry_interval),
    short ReceiveMaximum(p.receive_max),
    byte MaximumQos(p.max_qos),
    byte RetainAvailable(p.retain_available),
    long MaximumPacketSize(p.max_packet_size),
    string AssignedClientIdentifier(p.assigned_client_identifier.as_deref()),
    short TopicAliasMaximum(p.topic_alias_max),
    string ReasonString(p.reason_string.as_deref()),
    users UserProperty(&p.user_properties),
    byte WildcardSubscriptionAvailable(p.wildcard_subscription_available),
    byte SubscriptionIdentifiersAvailable(p.subscription_identifiers_available),
    byte SharedSubscriptionAvailable(p.shared_subscription_available),
    short ServerKeepAlive(p.server_keep_alive),
    string ResponseInformation(p.response_information.as_deref()),
    string ServerReference(p.server_reference.as_deref()),
    string AuthenticationMethod(p.authentication_method.as_deref()),
    binary AuthenticationData(p.authentication_data.as_deref()),
);

#[inline]
fn checked_connect_body_len(value: &ConnectProperties) -> Result<usize, Error> {
    let length = connect_body_len(value)?;
    if value.authentication_data.is_some() && value.authentication_method.is_none() {
        return Err(Error::ProtocolError);
    }
    Ok(length)
}

pub(in crate::v5) fn connect_properties(
    value: &ConnectProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let len = checked_connect_body_len(value)?;
    write_remaining_length(out, len)?;
    write_connect_fields(value, out)
}

pub(in crate::v5) fn will_properties(
    value: &LastWillProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let len = will_body_len(value)?;
    write_remaining_length(out, len)?;
    write_will_fields(value, out)
}

pub(in crate::v5) fn connack_properties(
    value: &ConnAckProperties,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let len = connack_body_len(value)?;
    write_remaining_length(out, len)?;
    write_connack_fields(value, out)
}

#[inline]
pub(in crate::v5) fn connect(
    connect: &Connect,
    will: Option<&LastWill>,
    auth: &ConnectAuth,
    output: &mut BytesMut,
    max: Option<u32>,
) -> Result<usize, Error> {
    let packet_body = connect
        .properties
        .as_ref()
        .map_or(Ok(0), checked_connect_body_len)?;
    let auth = match auth {
        ConnectAuth::None => ConnectAuthRef::None,
        ConnectAuth::Username { username } => ConnectAuthRef::Username { username },
        ConnectAuth::Password { password } => ConnectAuthRef::Password { password },
        ConnectAuth::UsernamePassword { username, password } => {
            ConnectAuthRef::UsernamePassword { username, password }
        }
    };
    let mut remaining = 10 + packet_body + len_len(packet_body) + string_len(&connect.client_id)?;
    let will = if let Some(will) = will {
        let topic =
            core::str::from_utf8(&will.topic).map_err(|source| Error::TopicNotUtf8 { source })?;
        let body = will.properties.as_ref().map_or(Ok(0), will_body_len)?;
        let utf8 = will
            .properties
            .as_ref()
            .is_some_and(|p| p.payload_format_indicator == Some(1));
        validate_will_content(topic, utf8, &will.message)?;
        remaining += body + len_len(body) + string_len(topic)? + bytes_len(&will.message)?;
        Some((will, topic, body))
    } else {
        None
    };
    // Packet and Will property lengths are bounded by the MQTT Remaining
    // Length maximum. All other strings and binary fields are bounded by u16.
    remaining += connect_auth_len(auth)?;
    let size = check_outgoing_size(remaining, max)?;

    write_fixed_header(output, 0x10, remaining)?;
    output.extend_from_slice(&connect_header(
        connect.keep_alive,
        connect.clean_start,
        will.map(|(will, _, _)| (will.qos, will.retain)),
        auth,
    ));
    write_remaining_length(output, packet_body)?;
    if let Some(properties) = &connect.properties {
        write_connect_fields(properties, output)?;
    }
    output.write_validated_str(&connect.client_id)?;
    if let Some((will, topic, body)) = will {
        write_remaining_length(output, body)?;
        if let Some(properties) = &will.properties {
            write_will_fields(properties, output)?;
        }
        output.write_validated_str(topic)?;
        output.write_mqtt_bytes(&will.message)?;
    }
    write_connect_auth(auth, output)?;
    Ok(size)
}

#[inline]
pub(super) fn connack(
    value: &ConnAck,
    output: &mut BytesMut,
    max: Option<u32>,
) -> Result<usize, Error> {
    if matches!(
        value.code,
        ConnectReturnCode::RefusedProtocolVersion
            | ConnectReturnCode::BadClientId
            | ConnectReturnCode::ServiceUnavailable
    ) {
        return Err(Error::IncorrectPacketFormat);
    }
    let reason = super::super::connack::connect_code(value.code);
    if value.session_present && reason != 0 {
        return Err(Error::ProtocolError);
    }
    let body = if let Some(properties) = &value.properties {
        let len = connack_body_len(properties)?;
        if reason == 0
            && properties.authentication_data.is_some()
            && properties.authentication_method.is_none()
        {
            return Err(Error::ProtocolError);
        }
        len
    } else {
        0
    };
    let remaining = 2 + len_len(body) + body;
    let size = check_outgoing_size(remaining, max)?;
    let flags = u8::from(value.session_present);
    if remaining < 128 {
        output.extend_from_slice(&[
            0x20,
            remaining.to_le_bytes()[0],
            flags,
            reason,
            body.to_le_bytes()[0],
        ]);
    } else {
        write_fixed_header(output, 0x20, remaining)?;
        output.extend_from_slice(&[flags, reason]);
        write_remaining_length(output, body)?;
    }
    if let Some(properties) = &value.properties {
        write_connack_fields(properties, output)?;
    }
    Ok(size)
}
