use super::{
    ConnAck, Connect, ConnectAuth, Disconnect, Error, PubAck, PubComp, PubRec, PubRel, Publish,
    UnsubAck,
};
use crate::borrowed::{
    ConnAckRef, ConnectAuthRef, ConnectRef, ConnectReturnCodeRef, LastWillRef, PacketIdRef,
    PacketRef, PublishRef,
};

pub(super) trait EncodeRef {
    fn packet_ref(&self) -> Result<PacketRef<'_>, Error>;
}

impl EncodeRef for Connect {
    fn packet_ref(&self) -> Result<PacketRef<'_>, Error> {
        let auth = match &self.auth {
            ConnectAuth::None => ConnectAuthRef::None,
            ConnectAuth::Username { username } => ConnectAuthRef::Username { username },
            ConnectAuth::UsernamePassword { username, password } => {
                ConnectAuthRef::UsernamePassword { username, password }
            }
        };
        let last_will = self.last_will.as_ref().map(|will| LastWillRef {
            topic: &will.topic,
            message: &will.message,
            qos: will.qos,
            retain: will.retain,
        });
        Ok(PacketRef::Connect(ConnectRef {
            keep_alive: self.keep_alive,
            client_id: &self.client_id,
            clean_session: self.clean_session,
            last_will,
            auth,
        }))
    }
}

impl EncodeRef for ConnAck {
    fn packet_ref(&self) -> Result<PacketRef<'_>, Error> {
        Ok(PacketRef::ConnAck(ConnAckRef {
            session_present: self.session_present,
            code: ConnectReturnCodeRef::from_u8(self.code as u8)?,
        }))
    }
}

#[inline]
pub(super) fn publish(
    value: &Publish,
    output: &mut bytes::BytesMut,
    max: usize,
) -> Result<usize, Error> {
    let view = PublishRef {
        dup: value.dup,
        qos: value.qos,
        retain: value.retain,
        topic: core::str::from_utf8(&value.topic)
            .map_err(|source| Error::TopicNotUtf8 { source })?,
        pkid: (value.qos != crate::QoS::AtMostOnce).then_some(value.pkid),
        payload: &value.payload,
    };
    crate::borrowed::write_owned_publish(&view, output, max)
}

macro_rules! packet_ids {
    ($($packet:ident),+ $(,)?) => {$(
        impl EncodeRef for $packet {
            fn packet_ref(&self) -> Result<PacketRef<'_>, Error> {
                Ok(PacketRef::$packet(PacketIdRef { pkid: self.pkid }))
            }
        }
    )+};
}

packet_ids!(PubAck, PubRec, PubRel, PubComp, UnsubAck);

impl EncodeRef for Disconnect {
    fn packet_ref(&self) -> Result<PacketRef<'_>, Error> {
        Ok(PacketRef::Disconnect)
    }
}
