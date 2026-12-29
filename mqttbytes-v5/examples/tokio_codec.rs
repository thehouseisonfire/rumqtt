use bytes::BytesMut;
use mqttbytes_v5::v5::{Codec, Packet};
use tokio_util::codec::{Decoder, Encoder};

fn main() -> Result<(), mqttbytes_v5::Error> {
    let mut codec = Codec {
        max_incoming_size: Some(1024),
        max_outgoing_size: Some(1024),
    };
    let mut input = BytesMut::from(&[0xc0, 0][..]);
    assert!(matches!(codec.decode(&mut input)?, Some(Packet::PingReq)));

    let mut output = BytesMut::new();
    codec.encode(Packet::PingResp, &mut output)?;
    assert_eq!(output.as_ref(), &[0xd0, 0]);
    Ok(())
}
