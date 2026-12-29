#![no_std]
#![deny(clippy::std_instead_of_core)]
#![deny(clippy::std_instead_of_alloc)]
#![doc = include_str!("../README.md")]

//! # mqttbytes
//!
//! This module contains the low level struct definitions required to assemble
//! and disassemble MQTT v5 packets in rumqttc.
//! The [`bytes`](https://docs.rs/bytes) crate is used internally.

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use bytes::{Bytes, BytesMut};
use core::slice::Iter;
use core::str::Utf8Error;
use mqttbytes_core::cursor::Error as CursorError;
use mqttbytes_core::primitives::{self as core_primitives, Error as PrimitiveError};

pub mod borrowed;
#[cfg(feature = "alloc")]
pub mod v5;

pub use borrowed::{PacketRef, decode, inspect};

pub use mqttbytes_core::{QoS, has_wildcards, matches, valid_topic};

/// Validates an MQTT 5 topic filter, including the syntax of shared subscriptions.
#[must_use]
pub fn valid_filter(filter: &str) -> bool {
    let Some(shared) = filter.strip_prefix("$share/") else {
        return mqttbytes_core::valid_filter(filter);
    };
    let Some((share_name, nested_filter)) = shared.split_once('/') else {
        return false;
    };

    !share_name.is_empty()
        && !share_name.contains(['+', '#', '\0'])
        && mqttbytes_core::valid_filter(nested_filter)
}

/// MQTT 5 AUTH reason code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthReasonCode {
    Success,
    Continue,
    ReAuthenticate,
}

impl AuthReasonCode {
    const fn from_wire(reason: u8) -> Option<Self> {
        match reason {
            0 => Some(Self::Success),
            0x18 => Some(Self::Continue),
            0x19 => Some(Self::ReAuthenticate),
            _ => None,
        }
    }

    const fn wire_code(&self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Continue => 0x18,
            Self::ReAuthenticate => 0x19,
        }
    }
}

/// Error during serialization and deserialization
#[non_exhaustive]
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Invalid return code received as response for connect = {0}")]
    InvalidConnectReturnCode(u8),
    #[error("Invalid reason = {0}")]
    InvalidReason(u8),
    #[error("Invalid remaining length = {0}")]
    InvalidRemainingLength(usize),
    #[error("Invalid protocol used")]
    InvalidProtocol,
    #[error("Invalid protocol level")]
    InvalidProtocolLevel(u8),
    #[error("Invalid packet format")]
    IncorrectPacketFormat,
    #[error("Invalid packet type = {0}")]
    InvalidPacketType(u8),
    #[error("Invalid retain forward rule = {0}")]
    InvalidRetainForwardRule(u8),
    #[error("Invalid QoS level = {0}")]
    InvalidQoS(u8),
    #[error("Invalid subscribe reason code = {0}")]
    InvalidSubscribeReasonCode(u8),
    #[error("Packet received has id Zero")]
    PacketIdZero,
    #[error("Empty Subscription")]
    EmptySubscription,
    #[error("Empty Unsubscription")]
    EmptyUnsubscription,
    #[error("Packet violates the MQTT protocol")]
    ProtocolError,
    #[cfg(feature = "alloc")]
    #[error("Packet violates the MQTT protocol with disconnect reason {0:?}")]
    ProtocolViolation(v5::DisconnectReasonCode),
    #[error("Payload size is incorrect")]
    PayloadSizeIncorrect,
    #[error("Payload is too long")]
    PayloadTooLong,
    #[error("Max Payload size of {max:?} has been exceeded by packet of {pkt_size:?} bytes")]
    PayloadSizeLimitExceeded { pkt_size: usize, max: u32 },
    #[error("Payload is required")]
    PayloadRequired,
    #[error("Payload is required = {0}")]
    PayloadNotUtf8(#[from] Utf8Error),
    #[error("Topic not utf-8: {source}")]
    TopicNotUtf8 { source: Utf8Error },
    #[error("Promised boundary crossed, contains {0} bytes")]
    BoundaryCrossed(usize),
    #[error("Packet is malformed")]
    MalformedPacket,
    #[error("Remaining length is malformed")]
    MalformedRemainingLength,
    #[error("Invalid property type = {0}")]
    InvalidPropertyType(u8),
    #[error("Topic alias is invalid")]
    TopicAliasInvalid,
    /// More bytes required to frame packet. Argument
    /// implies minimum additional bytes required to
    /// proceed further
    #[error("Insufficient number of bytes to frame packet, {0} more bytes required")]
    InsufficientBytes(usize),
    #[cfg(feature = "std")]
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "Cannot send packet of size '{pkt_size:?}'. It's greater than the broker's maximum packet size of: '{max:?}'"
    )]
    OutgoingPacketTooLarge { pkt_size: u32, max: u32 },
    #[error("Insufficient output capacity: required {required}, available {available}")]
    InsufficientCapacity { required: usize, available: usize },
    #[error("Packet length arithmetic overflow")]
    LengthOverflow,
    /// An unknown Property Identifier that exceeds the range of a single byte.
    #[error("Invalid property identifier = {0}")]
    InvalidPropertyIdentifier(usize),
    /// The AUTH property section did not include an Authentication Method.
    #[error("AUTH packet is missing its Authentication Method")]
    MissingAuthenticationMethod(AuthReasonCode),
    /// The AUTH packet violates a property rule classified as a Protocol Error.
    #[error("AUTH packet violates the MQTT protocol")]
    AuthProtocolError(AuthReasonCode),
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

#[cfg(test)]
mod error_tests {
    use super::Error;
    #[cfg(feature = "alloc")]
    use super::v5::DisconnectReasonCode;
    #[cfg(feature = "alloc")]
    use alloc::{format, string::ToString, vec::Vec};
    use core::error::Error as _;

    #[test]
    fn wrapped_errors_are_exposed_as_sources() {
        let input = core::hint::black_box([0xff]);
        let source = core::str::from_utf8(&input).unwrap_err();
        assert!(Error::PayloadNotUtf8(source).source().is_some());
        assert!(Error::TopicNotUtf8 { source }.source().is_some());

        #[cfg(feature = "std")]
        assert!(
            Error::Io(std::io::Error::other("test source"))
                .source()
                .is_some()
        );
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn display_preserves_public_error_messages() {
        let cases: Vec<(Error, &str)> = alloc::vec![
            (
                Error::InvalidConnectReturnCode(4),
                "Invalid return code received as response for connect = 4"
            ),
            (Error::InvalidReason(4), "Invalid reason = 4"),
            (
                Error::InvalidRemainingLength(4),
                "Invalid remaining length = 4"
            ),
            (Error::InvalidProtocol, "Invalid protocol used"),
            (Error::InvalidProtocolLevel(4), "Invalid protocol level"),
            (Error::IncorrectPacketFormat, "Invalid packet format"),
            (Error::InvalidPacketType(16), "Invalid packet type = 16"),
            (
                Error::InvalidRetainForwardRule(3),
                "Invalid retain forward rule = 3"
            ),
            (Error::InvalidQoS(3), "Invalid QoS level = 3"),
            (
                Error::InvalidSubscribeReasonCode(3),
                "Invalid subscribe reason code = 3"
            ),
            (Error::PacketIdZero, "Packet received has id Zero"),
            (Error::EmptySubscription, "Empty Subscription"),
            (Error::EmptyUnsubscription, "Empty Unsubscription"),
            (Error::ProtocolError, "Packet violates the MQTT protocol"),
            (
                Error::ProtocolViolation(DisconnectReasonCode::ProtocolError),
                "Packet violates the MQTT protocol with disconnect reason ProtocolError",
            ),
            (Error::PayloadSizeIncorrect, "Payload size is incorrect"),
            (Error::PayloadTooLong, "Payload is too long"),
            (
                Error::PayloadSizeLimitExceeded {
                    pkt_size: 9,
                    max: 8
                },
                "Max Payload size of 8 has been exceeded by packet of 9 bytes",
            ),
            (Error::PayloadRequired, "Payload is required"),
            (
                Error::BoundaryCrossed(8),
                "Promised boundary crossed, contains 8 bytes"
            ),
            (Error::MalformedPacket, "Packet is malformed"),
            (
                Error::MalformedRemainingLength,
                "Remaining length is malformed"
            ),
            (Error::InvalidPropertyType(3), "Invalid property type = 3"),
            (Error::TopicAliasInvalid, "Topic alias is invalid"),
            (
                Error::InsufficientBytes(2),
                "Insufficient number of bytes to frame packet, 2 more bytes required",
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

        let invalid_utf8 = core::str::from_utf8(core::hint::black_box(&[0xff])).unwrap_err();
        assert_eq!(
            Error::PayloadNotUtf8(invalid_utf8).to_string(),
            format!("Payload is required = {invalid_utf8}")
        );
        assert_eq!(
            Error::TopicNotUtf8 {
                source: invalid_utf8
            }
            .to_string(),
            format!("Topic not utf-8: {invalid_utf8}")
        );

        #[cfg(feature = "std")]
        assert_eq!(
            Error::Io(std::io::Error::other("test source")).to_string(),
            "IO: test source"
        );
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
    Auth,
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
    /// Returns an error if the packet type nibble is not a valid MQTT v5 packet
    /// type.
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
            15 => Ok(PacketType::Auth),
            _ => Err(Error::InvalidPacketType(num)),
        }
    }

    /// Returns the fixed-header flag bits (lower 4 bits of byte 1).
    #[must_use]
    pub const fn flags(&self) -> u8 {
        self.byte1 & 0x0F
    }

    /// Returns the size of full packet (fixed header + variable header + payload)
    /// Fixed header is enough to get the size of a frame in the stream
    #[must_use]
    pub const fn frame_length(&self) -> usize {
        self.header_len.saturating_add(self.remaining_len)
    }
}

/// Checks whether the stream contains a complete MQTT v5 packet within the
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
pub fn check(stream: Iter<u8>, max_packet_size: Option<u32>) -> Result<FixedHeader, Error> {
    let stream_len = stream.len();
    let fixed_header = parse_fixed_header(stream)?;
    if fixed_header.byte1 >> 4 == PacketType::Publish as u8 {
        if matches!(fixed_header.byte1 & 0x0e, 6 | 8 | 14) {
            return Err(Error::MalformedPacket);
        }
    } else {
        let packet = fixed_header.packet_type()?;
        borrowed::validate_flags(packet, fixed_header.byte1)?;
        if fixed_header.remaining_len != 0
            && matches!(packet, PacketType::PingReq | PacketType::PingResp)
        {
            return Err(Error::PayloadSizeIncorrect);
        }
    }

    // Don't let rogue connections attack with huge payloads.
    // Disconnect them before reading all that data
    let packet_size = fixed_header.frame_length();
    if let Some(max_size) = max_packet_size
        && packet_size > max_size as usize
    {
        return Err(Error::PayloadSizeLimitExceeded {
            pkt_size: packet_size,
            max: max_size,
        });
    }

    if stream_len < packet_size {
        return Err(Error::InsufficientBytes(packet_size - stream_len));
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

/// Reads a series of bytes with a length from a byte stream
#[cfg(feature = "alloc")]
fn read_mqtt_bytes(stream: &mut Bytes) -> Result<Bytes, Error> {
    core_primitives::read_mqtt_bytes(stream).map_err(Error::from)
}

/// Reads a string from bytes stream
#[cfg(feature = "alloc")]
fn read_mqtt_string(stream: &mut Bytes) -> Result<String, Error> {
    core_primitives::read_mqtt_string(stream).map_err(Error::from)
}

/// Validates MQTT UTF-8 encoded string bytes without allocating.
#[cfg(feature = "alloc")]
fn validate_mqtt_string(bytes: &[u8]) -> Result<&str, Error> {
    core_primitives::validate_mqtt_string(bytes).map_err(Error::from)
}

/// Serializes bytes to stream (including length)
#[cfg(feature = "alloc")]
fn write_mqtt_bytes(stream: &mut BytesMut, bytes: &[u8]) -> Result<(), Error> {
    core_primitives::write_mqtt_bytes(stream, bytes).map_err(Error::from)
}

/// Serializes a string to stream
#[cfg(feature = "alloc")]
fn write_mqtt_string(stream: &mut BytesMut, string: &str) -> Result<(), Error> {
    validate_mqtt_string(string.as_bytes())?;
    core_primitives::write_mqtt_string(stream, string).map_err(Error::from)
}

/// Writes remaining length to stream and returns number of bytes for remaining length
#[cfg(feature = "alloc")]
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

/// Return number of remaining length bytes required for encoding length
#[cfg(feature = "alloc")]
const fn len_len(len: usize) -> usize {
    core_primitives::len_len(len)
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

#[cfg(feature = "alloc")]
fn read_u8(stream: &mut Bytes) -> Result<u8, Error> {
    core_primitives::read_u8(stream).map_err(Error::from)
}
