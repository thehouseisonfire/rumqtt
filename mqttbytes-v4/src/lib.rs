#![no_std]
#![deny(clippy::std_instead_of_core)]
#![deny(clippy::std_instead_of_alloc)]
#![doc = include_str!("../README.md")]

//! # mqttbytes
//!
//! This module contains the low level struct definitions required to assemble
//! and disassemble MQTT 3.1.1 packets in rumqttc.
//! The [`bytes`](https://docs.rs/bytes) crate is used internally.

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "bench-instrumentation")]
use bytes::BufMut;
#[cfg(feature = "alloc")]
use bytes::BytesMut;
#[cfg(feature = "alloc")]
use core::fmt;
use core::slice::Iter;
use core::str::Utf8Error;
use mqttbytes_core::cursor::Error as CursorError;
use mqttbytes_core::primitives::{self as core_primitives, Error as PrimitiveError};

pub mod borrowed;
#[cfg(feature = "alloc")]
pub mod v4;

pub use borrowed::{PacketRef, decode, inspect};

pub use mqttbytes_core::{QoS, has_wildcards, matches, valid_filter, valid_topic};

/// Error during serialization and deserialization
#[non_exhaustive]
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Expected Connect, received: {0:?}")]
    NotConnect(PacketType),
    #[error("Unexpected Connect")]
    UnexpectedConnect,
    #[error("Invalid Connect return code: {0}")]
    InvalidConnectReturnCode(u8),
    #[error("Invalid protocol")]
    InvalidProtocol,
    #[error("Invalid protocol level: {0}")]
    InvalidProtocolLevel(u8),
    #[error("Incorrect packet format")]
    IncorrectPacketFormat,
    #[error("Invalid packet type: {0}")]
    InvalidPacketType(u8),
    #[error("Invalid property type: {0}")]
    InvalidPropertyType(u8),
    #[error("Invalid QoS level: {0}")]
    InvalidQoS(u8),
    #[error("Invalid subscribe reason code: {0}")]
    InvalidSubscribeReasonCode(u8),
    #[error("Packet id Zero")]
    PacketIdZero,
    #[error("Payload size is incorrect")]
    PayloadSizeIncorrect,
    #[error("payload is too long")]
    PayloadTooLong,
    #[error("payload size limit exceeded: {0}")]
    PayloadSizeLimitExceeded(usize),
    #[error("Payload required")]
    PayloadRequired,
    #[error("Topic is not UTF-8: {source}")]
    TopicNotUtf8 { source: Utf8Error },
    #[error("Promised boundary crossed: {0}")]
    BoundaryCrossed(usize),
    #[error("Malformed packet")]
    MalformedPacket,
    #[error("Malformed remaining length")]
    MalformedRemainingLength,
    #[error("A Subscribe packet must contain atleast one filter")]
    EmptySubscription,
    #[error("An Unsubscribe packet must contain at least one filter")]
    EmptyUnsubscription,
    /// More bytes required to frame packet. Argument
    /// implies minimum additional bytes required to
    /// proceed further
    #[error("At least {0} more bytes required to frame packet")]
    InsufficientBytes(usize),
    #[cfg(feature = "std")]
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "Cannot send packet of size '{pkt_size:?}'. It's greater than the broker's maximum packet size of: '{max:?}'"
    )]
    OutgoingPacketTooLarge { pkt_size: usize, max: usize },
    #[error("Insufficient output capacity: required {required}, available {available}")]
    InsufficientCapacity { required: usize, available: usize },
    #[error("Packet length arithmetic overflow")]
    LengthOverflow,
    /// A CONNECT with a zero-length `ClientId` and `CleanSession` set to 0.
    /// Servers reply with CONNACK 0x02 (Identifier rejected) per MQTT-3.1.3-8.
    #[error("Empty ClientId requires CleanSession to be set")]
    ClientIdentifierRejected,
}

impl From<PrimitiveError> for Error {
    fn from(error: PrimitiveError) -> Self {
        match error {
            PrimitiveError::PayloadTooLong { .. } => Self::PayloadTooLong,
            PrimitiveError::BoundaryCrossed(len) => Self::BoundaryCrossed(len),
            PrimitiveError::MalformedPacket => Self::MalformedPacket,
            PrimitiveError::MalformedRemainingLength => Self::MalformedRemainingLength,
            PrimitiveError::TopicNotUtf8 { source } => Self::TopicNotUtf8 { source },
            PrimitiveError::InsufficientBytes(required) => Self::InsufficientBytes(required),
        }
    }
}

impl From<CursorError> for Error {
    fn from(error: CursorError) -> Self {
        match error {
            CursorError::Primitive(error) => error.into(),
            CursorError::InsufficientCapacity {
                required,
                available,
            } => Self::InsufficientCapacity {
                required,
                available,
            },
            CursorError::LengthOverflow => Self::LengthOverflow,
        }
    }
}

#[cfg(all(test, feature = "alloc"))]
mod error_tests {
    use alloc::{format, string::ToString, vec::Vec};
    use core::error::Error as _;

    use super::{Error, PacketType};

    #[test]
    fn display_preserves_public_error_messages() {
        let invalid_utf8 = core::str::from_utf8(core::hint::black_box(&[0xff])).unwrap_err();
        let cases: Vec<(Error, &str)> = alloc::vec![
            (
                Error::NotConnect(PacketType::Publish),
                "Expected Connect, received: Publish"
            ),
            (Error::UnexpectedConnect, "Unexpected Connect"),
            (
                Error::InvalidConnectReturnCode(4),
                "Invalid Connect return code: 4"
            ),
            (Error::InvalidProtocol, "Invalid protocol"),
            (Error::InvalidProtocolLevel(4), "Invalid protocol level: 4"),
            (Error::IncorrectPacketFormat, "Incorrect packet format"),
            (Error::InvalidPacketType(15), "Invalid packet type: 15"),
            (Error::InvalidPropertyType(3), "Invalid property type: 3"),
            (Error::InvalidQoS(3), "Invalid QoS level: 3"),
            (
                Error::InvalidSubscribeReasonCode(3),
                "Invalid subscribe reason code: 3"
            ),
            (Error::PacketIdZero, "Packet id Zero"),
            (Error::PayloadSizeIncorrect, "Payload size is incorrect"),
            (Error::PayloadTooLong, "payload is too long"),
            (
                Error::PayloadSizeLimitExceeded(7),
                "payload size limit exceeded: 7"
            ),
            (Error::PayloadRequired, "Payload required"),
            (Error::BoundaryCrossed(8), "Promised boundary crossed: 8"),
            (Error::MalformedPacket, "Malformed packet"),
            (
                Error::MalformedRemainingLength,
                "Malformed remaining length"
            ),
            (
                Error::EmptySubscription,
                "A Subscribe packet must contain atleast one filter"
            ),
            (
                Error::EmptyUnsubscription,
                "An Unsubscribe packet must contain at least one filter"
            ),
            (
                Error::InsufficientBytes(2),
                "At least 2 more bytes required to frame packet"
            ),
            (
                Error::OutgoingPacketTooLarge {
                    pkt_size: 9,
                    max: 8
                },
                "Cannot send packet of size '9'. It's greater than the broker's maximum packet size of: '8'",
            ),
            (
                Error::InsufficientCapacity {
                    required: 9,
                    available: 8
                },
                "Insufficient output capacity: required 9, available 8",
            ),
            (Error::LengthOverflow, "Packet length arithmetic overflow"),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }

        let error = Error::TopicNotUtf8 {
            source: invalid_utf8,
        };
        assert_eq!(
            error.to_string(),
            format!("Topic is not UTF-8: {invalid_utf8}")
        );
        assert!(error.source().is_some());

        #[cfg(feature = "std")]
        {
            let error = Error::Io(std::io::Error::other("test source"));
            assert_eq!(error.to_string(), "IO: test source");
            assert!(error.source().is_some());
        }
    }
}

/// MQTT packet type
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    Connect = 1,
    ConnAck,
    Publish,
    PubAck,
    PubRec,
    PubRel,
    PubComp,
    Subscribe,
    SubAck,
    Unsubscribe,
    UnsubAck,
    PingReq,
    PingResp,
    Disconnect,
}

/// Packet type from a byte
///
/// ```text
///          7                          3                          0
///          +--------------------------+--------------------------+
/// byte 1   | MQTT Control Packet Type | Flags for each type      |
///          +--------------------------+--------------------------+
///          |         Remaining Bytes Len  (1/2/3/4 bytes)        |
///          +-----------------------------------------------------+
///
/// <https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html#_Toc385349207>
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd)]
pub struct FixedHeader {
    /// First byte of the stream. Used to identify packet types and
    /// several flags
    byte1: u8,
    /// Length of fixed header. Byte 1 + (1..4) bytes. So fixed header
    /// len can vary from 2 bytes to 5 bytes
    /// 1..4 bytes are variable length encoded to represent remaining length
    header_len: usize,
    /// Remaining length of the packet. Doesn't include fixed header bytes
    /// Represents variable header + payload size
    remaining_len: usize,
}

impl FixedHeader {
    #[must_use]
    pub const fn new(byte1: u8, remaining_len_len: usize, remaining_len: usize) -> Self {
        Self {
            byte1,
            header_len: remaining_len_len.saturating_add(1),
            remaining_len,
        }
    }

    /// Returns the MQTT packet type represented by this fixed header.
    ///
    /// # Errors
    ///
    /// Returns an error if the fixed-header flags are invalid for the decoded
    /// packet type.
    pub const fn packet_type(&self) -> Result<PacketType, Error> {
        let num = self.byte1 >> 4;
        match num {
            1 => Ok(PacketType::Connect),
            2 => Ok(PacketType::ConnAck),
            3 => Ok(PacketType::Publish),
            4 => Ok(PacketType::PubAck),
            5 => Ok(PacketType::PubRec),
            6 => Ok(PacketType::PubRel),
            7 => Ok(PacketType::PubComp),
            8 => Ok(PacketType::Subscribe),
            9 => Ok(PacketType::SubAck),
            10 => Ok(PacketType::Unsubscribe),
            11 => Ok(PacketType::UnsubAck),
            12 => Ok(PacketType::PingReq),
            13 => Ok(PacketType::PingResp),
            14 => Ok(PacketType::Disconnect),
            _ => Err(Error::InvalidPacketType(num)),
        }
    }

    /// Returns the size of full packet (fixed header + variable header + payload)
    /// Fixed header is enough to get the size of a frame in the stream
    #[must_use]
    pub const fn frame_length(&self) -> usize {
        self.header_len.saturating_add(self.remaining_len)
    }
}

/// Checks whether the stream contains a complete MQTT packet within the
/// configured size limit.
///
/// The fixed header is returned only if the existing bytes are enough to frame
/// the packet. The passed stream does not modify the parent stream's cursor. If
/// this function returns an error, the next `check` on the same parent stream
/// starts again with the cursor at `0`.
///
/// # Errors
///
/// Returns an error if the frame is incomplete, malformed, or exceeds
/// `max_packet_size`.
pub fn check(stream: Iter<u8>, max_packet_size: usize) -> Result<FixedHeader, Error> {
    let stream_len = stream.len();
    let fixed_header = parse_fixed_header(stream)?;
    if fixed_header.byte1 >> 4 == PacketType::Publish as u8 {
        match fixed_header.byte1 & 0x0e {
            6 | 14 => return Err(Error::InvalidQoS(3)),
            8 => return Err(Error::IncorrectPacketFormat),
            _ => {}
        }
    } else {
        let packet = fixed_header.packet_type()?;
        borrowed::validate_flags(packet, fixed_header.byte1)?;
        let expected_length = match packet {
            PacketType::PingReq | PacketType::PingResp | PacketType::Disconnect => 0,
            PacketType::ConnAck
            | PacketType::PubAck
            | PacketType::PubRec
            | PacketType::PubRel
            | PacketType::PubComp
            | PacketType::UnsubAck => 2,
            _ => fixed_header.remaining_len,
        };
        if fixed_header.remaining_len != expected_length {
            return Err(Error::PayloadSizeIncorrect);
        }
    }

    // Don't let rogue connections attack with huge payloads.
    // Disconnect them before reading all that data
    if fixed_header.remaining_len > max_packet_size {
        return Err(Error::PayloadSizeLimitExceeded(fixed_header.remaining_len));
    }

    let frame_length = fixed_header.frame_length();
    if stream_len < frame_length {
        return Err(Error::InsufficientBytes(frame_length - stream_len));
    }

    Ok(fixed_header)
}

fn parse_fixed_header(stream: Iter<u8>) -> Result<FixedHeader, Error> {
    let fixed_header = core_primitives::parse_fixed_header(stream).map_err(Error::from)?;
    Ok(FixedHeader::new(
        fixed_header.byte1,
        fixed_header.remaining_len_len,
        fixed_header.remaining_len,
    ))
}

/// Serializes bytes to stream (including length)
#[cfg(feature = "bench-instrumentation")]
fn write_mqtt_bytes(stream: &mut BytesMut, bytes: &[u8]) -> Result<(), Error> {
    core_primitives::write_mqtt_bytes(stream, bytes).map_err(Error::from)
}

/// Writes remaining length to stream and returns number of bytes for remaining length
#[cfg(feature = "bench-instrumentation")]
fn write_remaining_length(stream: &mut BytesMut, len: usize) -> Result<usize, Error> {
    core_primitives::write_remaining_length(stream, len).map_err(Error::from)
}

#[cfg(feature = "alloc")]
fn transactional_write<T>(
    stream: &mut BytesMut,
    write: impl FnOnce(&mut BytesMut) -> Result<T, Error>,
) -> Result<T, Error> {
    let initial_len = stream.len();
    match write(stream) {
        Ok(written) => Ok(written),
        Err(error) => {
            stream.truncate(initial_len);
            Err(error)
        }
    }
}

/// Maps a number to `QoS`
/// Decodes a `QoS` value from its wire representation.
///
/// # Errors
///
/// Returns an error if `num` does not encode a valid MQTT `QoS` level.
pub fn qos(num: u8) -> Result<QoS, Error> {
    mqttbytes_core::qos(num).ok_or(Error::InvalidQoS(num))
}

#[cfg(test)]
mod tests {
    use super::{Error, check};
    use core::error::Error as _;

    #[test]
    fn check_rejects_oversized_packet_on_partial_frame() {
        let stream = [0x30, 0x14];
        let result = check(stream.iter(), 10);

        assert!(matches!(result, Err(Error::PayloadSizeLimitExceeded(20))));
    }

    #[test]
    fn wrapped_errors_are_exposed_as_sources() {
        let input = core::hint::black_box([0xff]);
        let source = core::str::from_utf8(&input).unwrap_err();
        assert!(Error::TopicNotUtf8 { source }.source().is_some());

        #[cfg(feature = "std")]
        assert!(
            Error::Io(std::io::Error::other("test source"))
                .source()
                .is_some()
        );
    }
}
