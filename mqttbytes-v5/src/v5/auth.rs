use alloc::{string::String, vec::Vec};
use bytes::{Bytes, BytesMut};

use super::{AuthReasonCode, Error, FixedHeader, len_len};

/// Used to perform extended authentication exchange
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub code: AuthReasonCode,
    pub properties: Option<AuthProperties>,
}

impl Auth {
    pub const fn new(code: AuthReasonCode, properties: Option<AuthProperties>) -> Self {
        Self { code, properties }
    }

    pub(super) fn is_compact_success(&self) -> bool {
        matches!(self.code, AuthReasonCode::Success)
            && self.properties.as_ref().is_none_or(|properties| {
                properties.method.is_none()
                    && properties.data.is_none()
                    && properties.reason.is_none()
                    && properties.user_properties.is_empty()
            })
    }

    fn len(&self) -> usize {
        if self.is_compact_success() {
            return 0;
        }
        let properties_len = self.properties.as_ref().map_or(0, AuthProperties::len);
        1 + len_len(properties_len) + properties_len
    }

    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, bytes: Bytes) -> Result<Self, Error> {
        match super::Packet::read_frame(fixed_header, bytes, crate::PacketType::Auth)? {
            super::Packet::Auth(value) => Ok(value),
            _ => Err(Error::IncorrectPacketFormat),
        }
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<usize, Error> {
        super::Encode::encode(self, buffer, None)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AuthProperties {
    pub method: Option<String>,
    pub data: Option<Bytes>,
    pub reason: Option<String>,
    pub user_properties: Vec<(String, String)>,
}

impl AuthProperties {
    fn len(&self) -> usize {
        let mut len = 0;

        if let Some(method) = &self.method {
            let m_len = method.len();
            len += 1 + 2 + m_len;
        }

        if let Some(data) = &self.data {
            let d_len = data.len();
            len += 1 + 2 + d_len;
        }

        if let Some(reason) = &self.reason {
            let r_len = reason.len();
            len += 1 + 2 + r_len;
        }

        for (key, value) in &self.user_properties {
            let p_len = key.len() + value.len();
            len += 1 + 4 + p_len;
        }

        len
    }

    pub fn read(bytes: &mut Bytes) -> Result<Option<Self>, Error> {
        super::read_properties(bytes, crate::borrowed::Location::Auth).map_err(
            |error| match error {
                Error::ProtocolError => Error::MalformedPacket,
                error => error,
            },
        )
    }

    pub fn write(&self, buffer: &mut BytesMut) -> Result<(), Error> {
        super::encode::auth_properties(self, buffer)
    }
}

#[cfg(test)]
mod test {
    use super::super::test::{USER_PROP_KEY, USER_PROP_VAL};
    use super::*;
    use alloc::vec;
    use bytes::Buf;
    use bytes::BytesMut;
    use pretty_assertions::assert_eq;

    #[test]
    fn rejects_duplicate_singleton_properties_including_empty_values() {
        for identifier in [0x15, 0x16, 0x1f] {
            let mut properties = Bytes::from(vec![6, identifier, 0, 0, identifier, 0, 0]);
            assert!(matches!(
                AuthProperties::read(&mut properties),
                Err(Error::MalformedPacket)
            ));
        }
    }

    #[test]
    fn property_values_cannot_cross_the_declared_length() {
        let mut properties = Bytes::from_static(b"\x03\x15\x00\x01x");
        assert!(AuthProperties::read(&mut properties).is_err());
        let mut properties = Bytes::from_static(b"\x04\x15\x00\x00");
        assert!(matches!(
            AuthProperties::read(&mut properties),
            Err(Error::MalformedPacket)
        ));
    }

    #[test]
    fn rejects_trailing_auth_bytes() {
        let mut packet = BytesMut::from(&b"\xf0\x03\x18\x00\x00"[..]);
        assert!(matches!(
            super::super::Packet::read(&mut packet, None),
            Err(Error::MalformedPacket)
        ));
    }

    #[test]
    fn repeated_user_properties_preserve_order_and_empty_values() {
        let mut properties = Bytes::from_static(b"\x0c\x26\x00\x01k\x00\x00\x26\x00\x01k\x00\x00");
        let decoded = AuthProperties::read(&mut properties).unwrap().unwrap();
        assert_eq!(
            decoded.user_properties,
            vec![("k".into(), String::new()), ("k".into(), String::new())]
        );
        assert!(!properties.has_remaining());
    }

    #[test]
    fn length_calculation() {
        let mut dummy_bytes = BytesMut::new();
        // Use user_properties to pad the size to exceed ~128 bytes to make the
        // remaining_length field in the packet be 2 bytes long.
        let auth_props = AuthProperties {
            method: Some("Authentication Method".into()),
            data: Some("Authentication Data".into()),
            reason: None,
            user_properties: vec![(USER_PROP_KEY.into(), USER_PROP_VAL.into())],
        };

        let auth_pkt = Auth::new(AuthReasonCode::Continue, Some(auth_props));

        let size_from_size = auth_pkt.size();
        let size_from_write = auth_pkt.write(&mut dummy_bytes).unwrap();
        let size_from_bytes = dummy_bytes.len();

        assert_eq!(size_from_write, size_from_bytes);
        assert_eq!(size_from_size, size_from_bytes);
    }

    #[test]
    fn auth_requires_method_and_preserves_success_shorthand() {
        for auth in [
            Auth::new(AuthReasonCode::Continue, None),
            Auth::new(
                AuthReasonCode::ReAuthenticate,
                Some(AuthProperties::default()),
            ),
            Auth::new(
                AuthReasonCode::Success,
                Some(AuthProperties {
                    data: Some(Bytes::new()),
                    ..AuthProperties::default()
                }),
            ),
        ] {
            let mut bytes = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(auth.write(&mut bytes), Err(Error::ProtocolError)));
            assert_eq!(&bytes[..], b"prefix");
        }

        let success = Auth::new(AuthReasonCode::Success, None);
        let mut bytes = BytesMut::new();
        assert_eq!(success.size(), 2);
        assert_eq!(success.write(&mut bytes).unwrap(), 2);
        assert_eq!(&bytes[..], &[0xf0, 0x00]);
    }
}
