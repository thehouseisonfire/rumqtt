use super::{Error, FixedHeader, len_len};
use alloc::{string::String, vec::Vec};
use bytes::{Bytes, BytesMut};

/// Return code in connack
// This contains return codes for both MQTT v311 and v5
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectReturnCode {
    Success,
    RefusedProtocolVersion,
    BadClientId,
    ServiceUnavailable,
    UnspecifiedError,
    MalformedPacket,
    ProtocolError,
    ImplementationSpecificError,
    UnsupportedProtocolVersion,
    ClientIdentifierNotValid,
    BadUserNamePassword,
    NotAuthorized,
    ServerUnavailable,
    ServerBusy,
    Banned,
    BadAuthenticationMethod,
    TopicNameInvalid,
    PacketTooLarge,
    QuotaExceeded,
    PayloadFormatInvalid,
    RetainNotSupported,
    QoSNotSupported,
    UseAnotherServer,
    ServerMoved,
    ConnectionRateExceeded,
}

/// Acknowledgement to connect packet
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnAck {
    pub session_present: bool,
    pub code: ConnectReturnCode,
    pub properties: Option<ConnAckProperties>,
}

impl ConnAck {
    fn len(&self) -> usize {
        let mut len = 1  // session present
                    + 1; // code

        if let Some(p) = &self.properties {
            let properties_len = p.len();
            let properties_len_len = len_len(properties_len);
            len += properties_len_len + properties_len;
        } else {
            len += 1;
        }

        len
    }

    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::ConnAck)? {
            super::Packet::ConnAck(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnAckProperties {
    pub session_expiry_interval: Option<u32>,
    pub receive_max: Option<u16>,
    pub max_qos: Option<u8>,
    pub retain_available: Option<u8>,
    pub max_packet_size: Option<u32>,
    pub assigned_client_identifier: Option<String>,
    pub topic_alias_max: Option<u16>,
    pub reason_string: Option<String>,
    pub user_properties: Vec<(String, String)>,
    pub wildcard_subscription_available: Option<u8>,
    pub subscription_identifiers_available: Option<u8>,
    pub shared_subscription_available: Option<u8>,
    pub server_keep_alive: Option<u16>,
    pub response_information: Option<String>,
    pub server_reference: Option<String>,
    pub authentication_method: Option<String>,
    pub authentication_data: Option<Bytes>,
}

impl ConnAckProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        if self.session_expiry_interval.is_some() {
            len += 1 + 4;
        }

        if self.receive_max.is_some() {
            len += 1 + 2;
        }

        if self.max_qos.is_some() {
            len += 1 + 1;
        }

        if self.retain_available.is_some() {
            len += 1 + 1;
        }

        if self.max_packet_size.is_some() {
            len += 1 + 4;
        }

        if let Some(id) = &self.assigned_client_identifier {
            len += 1 + 2 + id.len();
        }

        if self.topic_alias_max.is_some() {
            len += 1 + 2;
        }

        if let Some(reason) = &self.reason_string {
            len += 1 + 2 + reason.len();
        }

        for (key, value) in &self.user_properties {
            len += 1 + 2 + key.len() + 2 + value.len();
        }

        if self.wildcard_subscription_available.is_some() {
            len += 1 + 1;
        }

        if self.subscription_identifiers_available.is_some() {
            len += 1 + 1;
        }

        if self.shared_subscription_available.is_some() {
            len += 1 + 1;
        }

        if self.server_keep_alive.is_some() {
            len += 1 + 2;
        }

        if let Some(info) = &self.response_information {
            len += 1 + 2 + info.len();
        }

        if let Some(reference) = &self.server_reference {
            len += 1 + 2 + reference.len();
        }

        if let Some(authentication_method) = &self.authentication_method {
            len += 1 + 2 + authentication_method.len();
        }

        if let Some(authentication_data) = &self.authentication_data {
            len += 1 + 2 + authentication_data.len();
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        super::read_properties(bytes, crate::borrowed::Location::ConnAck)
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::connack_properties(self, buffer)
    }
}

pub(super) fn connect_code(return_code: ConnectReturnCode) -> u8 {
    match return_code {
        ConnectReturnCode::Success => 0,
        ConnectReturnCode::UnspecifiedError => 128,
        ConnectReturnCode::MalformedPacket => 129,
        ConnectReturnCode::ProtocolError => 130,
        ConnectReturnCode::ImplementationSpecificError => 131,
        ConnectReturnCode::UnsupportedProtocolVersion => 132,
        ConnectReturnCode::ClientIdentifierNotValid => 133,
        ConnectReturnCode::BadUserNamePassword => 134,
        ConnectReturnCode::NotAuthorized => 135,
        ConnectReturnCode::ServerUnavailable => 136,
        ConnectReturnCode::ServerBusy => 137,
        ConnectReturnCode::Banned => 138,
        ConnectReturnCode::BadAuthenticationMethod => 140,
        ConnectReturnCode::TopicNameInvalid => 144,
        ConnectReturnCode::PacketTooLarge => 149,
        ConnectReturnCode::QuotaExceeded => 151,
        ConnectReturnCode::PayloadFormatInvalid => 153,
        ConnectReturnCode::RetainNotSupported => 154,
        ConnectReturnCode::QoSNotSupported => 155,
        ConnectReturnCode::UseAnotherServer => 156,
        ConnectReturnCode::ServerMoved => 157,
        ConnectReturnCode::ConnectionRateExceeded => 159,
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod test {
    use super::super::PropertyType;
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use crate::parse_fixed_header;
    use alloc::vec;
    use bytes::{Bytes, BytesMut};
    use pretty_assertions::assert_eq;

    #[test]
    fn connack_parsing_rejects_session_present_on_error() {
        let packet = Bytes::from_static(&[
            0x20, 0x03, // packet type + remaining length
            0x01, // Session Present
            0x87, // Not Authorized
            0x00, // properties length
        ]);
        let fixed_header = FixedHeader::new(0x20, 1, 3);

        let result = ConnAck::read(fixed_header, packet);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn connack_encoding_rejects_session_present_on_error() {
        let connack = ConnAck {
            session_present: true,
            code: ConnectReturnCode::NotAuthorized,
            properties: None,
        };
        let mut buffer = BytesMut::from(&b"prefix"[..]);

        let result = connack.write(&mut buffer);

        assert!(matches!(result, Err(Error::ProtocolError)));
        assert_eq!(&buffer[..], b"prefix");
    }

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let connack_props = ConnAckProperties {
            session_expiry_interval: None,
            receive_max: None,
            max_qos: None,
            retain_available: None,
            max_packet_size: None,
            assigned_client_identifier: None,
            topic_alias_max: None,
            reason_string: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
            wildcard_subscription_available: None,
            subscription_identifiers_available: None,
            shared_subscription_available: None,
            server_keep_alive: None,
            response_information: None,
            server_reference: None,
            authentication_method: None,
            authentication_data: None,
        };

        let connack_pkt = ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: Some(connack_props),
        };

        let size_from_size = connack_pkt.size();
        let size_from_write = connack_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn read_rejects_receive_maximum_zero() {
        let mut bytes = Bytes::from_static(&[
            0x03, // properties length
            0x21, // ReceiveMaximum property
            0x00, 0x00, // value = 0
        ]);
        let result = ConnAckProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn read_rejects_invalid_retain_available() {
        let mut bytes = Bytes::from_static(&[
            0x02, // properties length
            PropertyType::RetainAvailable as u8,
            0x02, // invalid value
        ]);

        let result = ConnAckProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn read_rejects_duplicate_retain_available() {
        let mut bytes = Bytes::from_static(&[
            0x04, // properties length
            PropertyType::RetainAvailable as u8,
            0x00,
            PropertyType::RetainAvailable as u8,
            0x01,
        ]);

        let result = ConnAckProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn read_rejects_invalid_capability_property_values() {
        for property_type in [
            PropertyType::MaximumQos,
            PropertyType::RetainAvailable,
            PropertyType::WildcardSubscriptionAvailable,
            PropertyType::SubscriptionIdentifierAvailable,
            PropertyType::SharedSubscriptionAvailable,
        ] {
            let mut bytes = Bytes::from(vec![
                0x02, // properties length
                property_type as u8,
                0x02, // invalid boolean/Maximum QoS value
            ]);

            let result = ConnAckProperties::read(&mut bytes);

            assert!(
                matches!(result, Err(Error::ProtocolError)),
                "property {property_type:?} was accepted"
            );
        }
    }

    #[test]
    fn read_rejects_duplicate_capability_properties() {
        for property_type in [
            PropertyType::MaximumQos,
            PropertyType::RetainAvailable,
            PropertyType::WildcardSubscriptionAvailable,
            PropertyType::SubscriptionIdentifierAvailable,
            PropertyType::SharedSubscriptionAvailable,
        ] {
            let mut bytes = Bytes::from(vec![
                0x04, // properties length
                property_type as u8,
                0x00,
                property_type as u8,
                0x01,
            ]);

            let result = ConnAckProperties::read(&mut bytes);

            assert!(
                matches!(result, Err(Error::ProtocolError)),
                "duplicate property {property_type:?} was accepted"
            );
        }
    }

    #[test]
    fn write_rejects_invalid_capability_property_values_transactionally() {
        for property_index in 0..5 {
            let mut properties = ConnAckProperties {
                session_expiry_interval: None,
                receive_max: None,
                max_qos: None,
                retain_available: None,
                max_packet_size: None,
                assigned_client_identifier: None,
                topic_alias_max: None,
                reason_string: None,
                user_properties: vec![],
                wildcard_subscription_available: None,
                subscription_identifiers_available: None,
                shared_subscription_available: None,
                server_keep_alive: None,
                response_information: None,
                server_reference: None,
                authentication_method: None,
                authentication_data: None,
            };
            match property_index {
                0 => properties.max_qos = Some(2),
                1 => properties.retain_available = Some(2),
                2 => properties.wildcard_subscription_available = Some(2),
                3 => properties.subscription_identifiers_available = Some(2),
                4 => properties.shared_subscription_available = Some(2),
                _ => unreachable!(),
            }
            let mut buffer = BytesMut::from(&b"prefix"[..]);

            let result = properties.write(&mut buffer);

            assert!(matches!(result, Err(Error::ProtocolError)));
            assert_eq!(&buffer[..], b"prefix");
        }
    }

    #[test]
    fn read_decodes_server_keep_alive() {
        let mut bytes = Bytes::from_static(&[
            0x03, // properties length
            PropertyType::ServerKeepAlive as u8,
            0x04,
            0xd2, // server keep alive = 1234
        ]);

        let properties = ConnAckProperties::read(&mut bytes).unwrap().unwrap();

        assert_eq!(properties.server_keep_alive, Some(1234));
    }

    #[test]
    fn read_decodes_assigned_client_identifier() {
        let mut bytes = Bytes::from_static(&[
            0x10, // properties length
            PropertyType::AssignedClientIdentifier as u8,
            0x00,
            0x0d, // string length = 13
            b's',
            b'e',
            b'r',
            b'v',
            b'e',
            b'r',
            b'-',
            b'c',
            b'l',
            b'i',
            b'e',
            b'n',
            b't',
        ]);

        let properties = ConnAckProperties::read(&mut bytes).unwrap().unwrap();

        assert_eq!(
            properties.assigned_client_identifier.as_deref(),
            Some("server-client")
        );
    }

    #[test]
    fn read_rejects_duplicate_assigned_client_identifier() {
        let mut bytes = Bytes::from_static(&[
            0x0a, // properties length
            PropertyType::AssignedClientIdentifier as u8,
            0x00,
            0x02,
            b'i',
            b'd',
            PropertyType::AssignedClientIdentifier as u8,
            0x00,
            0x02,
            b'i',
            b'd',
        ]);

        let result = ConnAckProperties::read(&mut bytes);

        assert!(matches!(result, Err(Error::ProtocolError)));
    }

    #[test]
    fn connack_decodes_qos_not_supported_reason_code() {
        let mut bytes = BytesMut::from(
            &[
                0x20, // CONNACK
                0x03, // remaining length
                0x00, // session present = false
                0x9B, // QoS not supported
                0x00, // properties length = 0
            ][..],
        );

        let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
        let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();
        let connack = ConnAck::read(fixed_header, packet_bytes).unwrap();

        assert_eq!(connack.code, ConnectReturnCode::QoSNotSupported);
    }

    #[test]
    fn connack_rejects_nonzero_reserved_acknowledge_flag_bits() {
        let mut bytes = BytesMut::from(
            &[
                0x20, // CONNACK fixed header with valid flags
                0x03, // remaining length
                0x02, // invalid acknowledge flags: reserved bit 1 set
                0x00, // Success
                0x00, // properties length = 0
            ][..],
        );

        let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
        let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();
        let err = ConnAck::read(fixed_header, packet_bytes).unwrap_err();

        assert!(matches!(err, Error::IncorrectPacketFormat));
    }

    #[test]
    fn connack_decodes_retain_not_supported_reason_code() {
        let mut bytes = BytesMut::from(
            &[
                0x20, // CONNACK
                0x03, // remaining length
                0x00, // session present = false
                0x9A, // Retain not supported
                0x00, // properties length = 0
            ][..],
        );

        let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
        let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();
        let connack = ConnAck::read(fixed_header, packet_bytes).unwrap();

        assert_eq!(connack.code, ConnectReturnCode::RetainNotSupported);
    }

    #[test]
    fn connack_decodes_client_identifier_not_valid_reason_code() {
        let mut bytes = BytesMut::from(
            &[
                0x20, // CONNACK
                0x03, // remaining length
                0x00, // session present = false
                0x85, // Client Identifier not valid
                0x00, // properties length = 0
            ][..],
        );

        let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
        let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();
        let connack = ConnAck::read(fixed_header, packet_bytes).unwrap();

        assert_eq!(connack.code, ConnectReturnCode::ClientIdentifierNotValid);
    }

    #[test]
    fn connack_decodes_all_mqtt5_connect_reason_codes() {
        let valid_reason_codes = [
            (0x00, ConnectReturnCode::Success),
            (0x80, ConnectReturnCode::UnspecifiedError),
            (0x81, ConnectReturnCode::MalformedPacket),
            (0x82, ConnectReturnCode::ProtocolError),
            (0x83, ConnectReturnCode::ImplementationSpecificError),
            (0x84, ConnectReturnCode::UnsupportedProtocolVersion),
            (0x85, ConnectReturnCode::ClientIdentifierNotValid),
            (0x86, ConnectReturnCode::BadUserNamePassword),
            (0x87, ConnectReturnCode::NotAuthorized),
            (0x88, ConnectReturnCode::ServerUnavailable),
            (0x89, ConnectReturnCode::ServerBusy),
            (0x8A, ConnectReturnCode::Banned),
            (0x8C, ConnectReturnCode::BadAuthenticationMethod),
            (0x90, ConnectReturnCode::TopicNameInvalid),
            (0x95, ConnectReturnCode::PacketTooLarge),
            (0x97, ConnectReturnCode::QuotaExceeded),
            (0x99, ConnectReturnCode::PayloadFormatInvalid),
            (0x9A, ConnectReturnCode::RetainNotSupported),
            (0x9B, ConnectReturnCode::QoSNotSupported),
            (0x9C, ConnectReturnCode::UseAnotherServer),
            (0x9D, ConnectReturnCode::ServerMoved),
            (0x9F, ConnectReturnCode::ConnectionRateExceeded),
        ];

        for (reason_code, expected) in valid_reason_codes {
            let mut bytes = BytesMut::from(&[0x20, 0x03, 0x00, reason_code, 0x00][..]);
            let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
            let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();

            let connack = ConnAck::read(fixed_header, packet_bytes).unwrap();

            assert_eq!(connack.code, expected, "reason code 0x{reason_code:02X}");
        }
    }

    #[test]
    fn connack_rejects_invalid_reason_code() {
        let mut bytes = BytesMut::from(
            &[
                0x20, // CONNACK
                0x03, // remaining length
                0x00, // session present = false
                0xFF, // invalid reason code
                0x00, // properties length = 0
            ][..],
        );

        let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
        let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();
        let err = ConnAck::read(fixed_header, packet_bytes).unwrap_err();

        assert!(matches!(err, Error::InvalidConnectReturnCode(0xFF)));
    }

    #[test]
    fn connack_rejects_every_non_connect_reason_code() {
        let valid_reason_codes = [
            0x00, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x8C, 0x90,
            0x95, 0x97, 0x99, 0x9A, 0x9B, 0x9C, 0x9D, 0x9F,
        ];

        for reason_code in u8::MIN..=u8::MAX {
            if valid_reason_codes.contains(&reason_code) {
                continue;
            }

            let mut bytes = BytesMut::from(&[0x20, 0x03, 0x00, reason_code, 0x00][..]);
            let fixed_header = parse_fixed_header(bytes.iter()).unwrap();
            let packet_bytes = bytes.split_to(fixed_header.frame_length()).freeze();

            let err = ConnAck::read(fixed_header, packet_bytes).unwrap_err();

            assert!(
                matches!(err, Error::InvalidConnectReturnCode(code) if code == reason_code),
                "reason code 0x{reason_code:02X} returned {err:?}"
            );
        }
    }
}
