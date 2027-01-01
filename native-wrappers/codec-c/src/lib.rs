//! Standalone C binding for the borrowed MQTT codecs. See include/mqttbytes.h.
#![deny(unsafe_op_in_unsafe_fn)]
mod decode;
mod encode;
mod properties;

use mqttbytes_core::primitives::{self, MAX_REMAINING_LENGTH};
use mqttbytes_v4::borrowed as v4;
use mqttbytes_v5::borrowed as v5;
use std::{ffi::c_void, ptr, slice};

pub const MQTTBYTES_ABI_VERSION: u32 = 1;
pub const MQTTBYTES_CAP_V4: u32 = 1;
pub const MQTTBYTES_CAP_V5: u32 = 2;
pub const MQTTBYTES_CAP_VISIT: u32 = 4;
pub const MQTTBYTES_MAX_ITEMS: usize = 65535;

pub const MQTTBYTES_OK: u32 = 0;
pub const MQTTBYTES_INVALID_ARGUMENT: u32 = 1;
pub const MQTTBYTES_INCOMPLETE: u32 = 2;
pub const MQTTBYTES_MALFORMED: u32 = 3;
pub const MQTTBYTES_SIZE_LIMIT: u32 = 4;
pub const MQTTBYTES_ITEM_LIMIT: u32 = 5;
pub const MQTTBYTES_NO_SPACE: u32 = 6;
pub const MQTTBYTES_INVALID_UTF8: u32 = 7;
pub const MQTTBYTES_INVALID_PROPERTY: u32 = 8;
pub const MQTTBYTES_INVALID_REASON: u32 = 9;
pub const MQTTBYTES_INVALID_QOS: u32 = 10;
pub const MQTTBYTES_INVALID_PACKET_ID: u32 = 11;
pub const MQTTBYTES_INVALID_LENGTH: u32 = 12;
pub const MQTTBYTES_INVALID_VERSION: u32 = 13;

pub const MQTTBYTES_CONNECT: u8 = 1;
pub const MQTTBYTES_CONNACK: u8 = 2;
pub const MQTTBYTES_PUBLISH: u8 = 3;
pub const MQTTBYTES_PUBACK: u8 = 4;
pub const MQTTBYTES_PUBREC: u8 = 5;
pub const MQTTBYTES_PUBREL: u8 = 6;
pub const MQTTBYTES_PUBCOMP: u8 = 7;
pub const MQTTBYTES_SUBSCRIBE: u8 = 8;
pub const MQTTBYTES_SUBACK: u8 = 9;
pub const MQTTBYTES_UNSUBSCRIBE: u8 = 10;
pub const MQTTBYTES_UNSUBACK: u8 = 11;
pub const MQTTBYTES_PINGREQ: u8 = 12;
pub const MQTTBYTES_PINGRESP: u8 = 13;
pub const MQTTBYTES_DISCONNECT: u8 = 14;
pub const MQTTBYTES_AUTH: u8 = 15;

pub const MQTTBYTES_PAYLOAD_FORMAT_INDICATOR: u8 = 1;
pub const MQTTBYTES_MESSAGE_EXPIRY_INTERVAL: u8 = 2;
pub const MQTTBYTES_CONTENT_TYPE: u8 = 3;
pub const MQTTBYTES_RESPONSE_TOPIC: u8 = 8;
pub const MQTTBYTES_CORRELATION_DATA: u8 = 9;
pub const MQTTBYTES_SUBSCRIPTION_IDENTIFIER: u8 = 11;
pub const MQTTBYTES_SESSION_EXPIRY_INTERVAL: u8 = 17;
pub const MQTTBYTES_ASSIGNED_CLIENT_IDENTIFIER: u8 = 18;
pub const MQTTBYTES_SERVER_KEEP_ALIVE: u8 = 19;
pub const MQTTBYTES_AUTHENTICATION_METHOD: u8 = 21;
pub const MQTTBYTES_AUTHENTICATION_DATA: u8 = 22;
pub const MQTTBYTES_REQUEST_PROBLEM_INFORMATION: u8 = 23;
pub const MQTTBYTES_WILL_DELAY_INTERVAL: u8 = 24;
pub const MQTTBYTES_REQUEST_RESPONSE_INFORMATION: u8 = 25;
pub const MQTTBYTES_RESPONSE_INFORMATION: u8 = 26;
pub const MQTTBYTES_SERVER_REFERENCE: u8 = 28;
pub const MQTTBYTES_REASON_STRING: u8 = 31;
pub const MQTTBYTES_RECEIVE_MAXIMUM: u8 = 33;
pub const MQTTBYTES_TOPIC_ALIAS_MAXIMUM: u8 = 34;
pub const MQTTBYTES_TOPIC_ALIAS: u8 = 35;
pub const MQTTBYTES_MAXIMUM_QOS: u8 = 36;
pub const MQTTBYTES_RETAIN_AVAILABLE: u8 = 37;
pub const MQTTBYTES_USER_PROPERTY: u8 = 38;
pub const MQTTBYTES_MAXIMUM_PACKET_SIZE: u8 = 39;
pub const MQTTBYTES_WILDCARD_SUBSCRIPTION_AVAILABLE: u8 = 40;
pub const MQTTBYTES_SUBSCRIPTION_IDENTIFIERS_AVAILABLE: u8 = 41;
pub const MQTTBYTES_SHARED_SUBSCRIPTION_AVAILABLE: u8 = 42;

/// On success size is the first frame length. INCOMPLETE reports additional
/// input needed, `NO_SPACE` and `SIZE_LIMIT` report total required bytes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MqttResult {
    pub status: u32,
    pub size: usize,
}

type Result<T> = std::result::Result<T, MqttResult>;

impl MqttResult {
    const fn error(status: u32) -> Self {
        Self { status, size: 0 }
    }
    const fn ok(size: usize) -> Self {
        Self {
            status: MQTTBYTES_OK,
            size,
        }
    }
}

const INVALID: MqttResult = MqttResult::error(MQTTBYTES_INVALID_ARGUMENT);
const BAD_LENGTH: MqttResult = MqttResult::error(MQTTBYTES_INVALID_LENGTH);
const BAD_PROPERTY: MqttResult = MqttResult::error(MQTTBYTES_INVALID_PROPERTY);
const BAD_REASON: MqttResult = MqttResult::error(MQTTBYTES_INVALID_REASON);
const LIMIT: MqttResult = MqttResult::error(MQTTBYTES_ITEM_LIMIT);
const BAD_VERSION: MqttResult = MqttResult::error(MQTTBYTES_INVALID_VERSION);
const BAD_UTF8: MqttResult = MqttResult::error(MQTTBYTES_INVALID_UTF8);

// Only framing can request more input. A length error inside an already
// complete frame must never cause the caller to wait for a following packet.
macro_rules! codec_errors {
    ($module:ident, $($extra:pat => $status:expr,)*) => {
        impl From<$module::Error> for MqttResult {
            fn from(error: $module::Error) -> Self {
                use $module::Error::*;
                match error {
                    InsufficientCapacity {required,..} => Self {status: MQTTBYTES_NO_SPACE, size: required},
                    TopicNotUtf8 {..} => BAD_UTF8,
                    InvalidConnectReturnCode(_) | InvalidSubscribeReasonCode(_) => BAD_REASON,
                    InvalidPropertyType(_) => BAD_PROPERTY,
                    InvalidQoS(_) => Self::error(MQTTBYTES_INVALID_QOS),
                    PacketIdZero => Self::error(MQTTBYTES_INVALID_PACKET_ID),
                    MalformedRemainingLength | PayloadTooLong | LengthOverflow | PayloadSizeIncorrect
                        | BoundaryCrossed(_) | InsufficientBytes(_) => BAD_LENGTH,
                    $($extra => $status,)*
                    _ => Self::error(MQTTBYTES_MALFORMED),
                }
            }
        }
    }
}
codec_errors!(mqttbytes_v4,);
codec_errors!(mqttbytes_v5,
    InvalidReason(_) => BAD_REASON,
    PayloadNotUtf8(_) => BAD_UTF8,
    InvalidPropertyIdentifier(_) | MissingAuthenticationMethod(_) | AuthProtocolError(_) => BAD_PROPERTY,
    InvalidRemainingLength(_) => BAD_LENGTH,
);

/// Byte strings are length-delimited. NULL requires len = 0.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MqttBytes {
    pub data: *const u8,
    pub len: usize,
}

impl From<&[u8]> for MqttBytes {
    fn from(bytes: &[u8]) -> Self {
        Self {
            data: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}

impl From<&str> for MqttBytes {
    fn from(s: &str) -> Self {
        s.as_bytes().into()
    }
}

/// Use number for numeric properties, value for binary/text, and both
/// key and value for User Property. Zero unused fields.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MqttProperty {
    pub id: u8,
    pub number: u32,
    pub key: MqttBytes,
    pub value: MqttBytes,
}

/// Only path applies to UNSUBSCRIBE. MQTT 3.1.1 SUBSCRIBE uses path and qos.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MqttFilter {
    pub path: MqttBytes,
    pub qos: u8,
    pub no_local: u8,
    pub retain_as_published: u8,
    pub retain_handling: u8,
}

/// Zero-initialize before building. Use MQTT protocol level 4 or 5, packet
/// type 1..15 and raw reason codes. Flags are 0 or 1.
///
/// A non-NULL username, password or `will_topic` marks presence even at
/// length zero. Zero `packet_id` means absent for `QoS` 0. Arrays preserve wire order.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MqttFields {
    pub version: u8,
    pub kind: u8,
    pub packet_id: u16,
    pub reason: u8,
    pub session_present: u8,
    pub clean_start: u8,
    pub keep_alive: u16,
    pub client_id: MqttBytes,
    pub username: MqttBytes,
    pub password: MqttBytes,
    pub will_topic: MqttBytes,
    pub will_payload: MqttBytes,
    pub will_qos: u8,
    pub will_retain: u8,
    pub will_properties: *const MqttProperty,
    pub will_property_count: usize,
    pub dup: u8,
    pub qos: u8,
    pub retain: u8,
    pub topic: MqttBytes,
    pub payload: MqttBytes,
    pub properties: *const MqttProperty,
    pub property_count: usize,
    pub filters: *const MqttFilter,
    pub filter_count: usize,
    pub reasons: MqttBytes,
}

// Every pointer in the projection refers to immutable Vec storage owned by
// the packet. Moving the handle never moves or resizes these allocations.
pub struct MqttPacket {
    wire: Vec<u8>,
    view: decode::View,
}

unsafe fn array<'a, T>(data: *const T, len: usize) -> Result<&'a [T]> {
    if len == 0 {
        return Ok(&[]);
    }
    if data.is_null() || !data.is_aligned() || len > isize::MAX as usize / size_of::<T>() {
        return Err(INVALID);
    }
    // SAFETY: the caller guarantees a single readable allocation for len elements.
    Ok(unsafe { slice::from_raw_parts(data, len) })
}

#[unsafe(no_mangle)]
pub const extern "C" fn mqttbytes_abi_version() -> u32 {
    MQTTBYTES_ABI_VERSION
}

#[unsafe(no_mangle)]
pub const extern "C" fn mqttbytes_capabilities() -> u32 {
    MQTTBYTES_CAP_V4 | MQTTBYTES_CAP_V5 | MQTTBYTES_CAP_VISIT
}

fn frame(version: u8, input: &[u8], max_size: usize) -> Result<&[u8]> {
    // Native v4 limits Remaining Length, v5 limits total size. Inspect
    // once and apply a uniform whole-frame limit, even with a partial body.
    let incomplete = |size| {
        if max_size != 0
            && let Ok(header) = primitives::parse_fixed_header(input.iter())
            && header.frame_length() > max_size
        {
            return MqttResult {
                status: MQTTBYTES_SIZE_LIMIT,
                size: header.frame_length(),
            };
        }
        MqttResult {
            status: MQTTBYTES_INCOMPLETE,
            size,
        }
    };
    let size = match version {
        4 => match v4::inspect(input, MAX_REMAINING_LENGTH) {
            Err(mqttbytes_v4::Error::InsufficientBytes(n)) => return Err(incomplete(n)),
            result => result?.frame_len,
        },
        5 => match v5::inspect(input, None) {
            Err(mqttbytes_v5::Error::InsufficientBytes(n)) => return Err(incomplete(n)),
            result => result?.frame_len,
        },
        _ => return Err(BAD_VERSION),
    };
    if max_size != 0 && size > max_size {
        return Err(MqttResult {
            status: MQTTBYTES_SIZE_LIMIT,
            size,
        });
    }
    Ok(&input[..size])
}

/// Check framing only. `max_size` includes the fixed header, 0 permits the MQTT maximum.
///
/// # Safety
/// Input must be readable for its length during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_inspect(
    version: u8,
    input: MqttBytes,
    max_size: usize,
) -> MqttResult {
    unsafe { array(input.data, input.len) }
        .and_then(|s| frame(version, s, max_size))
        .map_or_else(|e| e, |s| MqttResult::ok(s.len()))
}

/// Validate a frame and optionally visit its fields without copying the payload.
///
/// # Safety
/// Keep input readable and immutable through return. The synchronous callback
/// must not unwind, retain any views, or modify the input or fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_visit(
    version: u8,
    input: MqttBytes,
    max_size: usize,
    visit: Option<unsafe extern "C" fn(*const MqttFields, *mut c_void)>,
    context: *mut c_void,
) -> MqttResult {
    let run = || {
        let wire = frame(version, unsafe { array(input.data, input.len) }?, max_size)?;
        let view = decode::View::parse(version, wire)?;
        if let Some(callback) = visit {
            unsafe { callback(&raw const view.fields, context) };
        }
        Ok(MqttResult::ok(wire.len()))
    };
    run().unwrap_or_else(|e| e)
}

impl MqttPacket {
    fn parse(version: u8, wire: Vec<u8>) -> Result<Self> {
        let view = decode::View::parse(version, &wire)?;
        Ok(Self { wire, view })
    }
}

unsafe fn create(
    out: *mut *mut MqttPacket,
    build: impl FnOnce() -> Result<MqttPacket>,
) -> MqttResult {
    if out.is_null() {
        return INVALID;
    }
    unsafe { out.write(ptr::null_mut()) };
    match build() {
        Ok(packet) => {
            let size = packet.wire.len();
            unsafe { out.write(Box::into_raw(Box::new(packet))) };
            MqttResult::ok(size)
        }
        Err(e) => e,
    }
}

/// Copy and decode the first frame. On failure *out is NULL.
///
/// # Safety
/// Input must be readable during the call. Supply a separate writable out slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_decode(
    version: u8,
    input: MqttBytes,
    max_size: usize,
    out: *mut *mut MqttPacket,
) -> MqttResult {
    unsafe {
        create(out, || {
            let wire = frame(version, array(input.data, input.len)?, max_size)?;
            MqttPacket::parse(version, wire.to_vec())
        })
    }
}

/// Validate and build an owned packet. On failure *out is NULL.
///
/// # Safety
/// Supply readable initialized fields and arrays and a separate writable out slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_packet_new(
    fields: *const MqttFields,
    out: *mut *mut MqttPacket,
) -> MqttResult {
    unsafe { create(out, || encode::build(fields)) }
}

/// Replace all fields atomically. A failed update preserves existing views.
///
/// # Safety
/// Use an exclusive live handle. Input may refer to its current fields.
/// Successful replacement invalidates all previously returned views.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_packet_set(
    packet: *mut MqttPacket,
    fields: *const MqttFields,
) -> MqttResult {
    if packet.is_null() {
        return INVALID;
    }
    match unsafe { encode::build(fields) } {
        Ok(new) => {
            let size = new.wire.len();
            unsafe { *packet = new };
            MqttResult::ok(size)
        }
        Err(e) => e,
    }
}

/// Get a shallow field snapshot and/or the original validated wire bytes.
///
/// # Safety
/// Use a live handle and separate writable output slots (either may be NULL).
/// Pointers remain read-only and valid until successful replacement or free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_packet_get(
    packet: *const MqttPacket,
    fields: *mut MqttFields,
    wire: *mut MqttBytes,
) -> MqttResult {
    let Some(packet) = (unsafe { packet.as_ref() }) else {
        return INVALID;
    };
    if !fields.is_null() {
        unsafe { fields.write(packet.view.fields) };
    }
    if !wire.is_null() {
        unsafe { wire.write(packet.wire.as_slice().into()) };
    }
    MqttResult::ok(packet.wire.len())
}

/// # Safety
/// Pass NULL or a uniquely owned live handle once. All views expire.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_packet_free(packet: *mut MqttPacket) {
    if !packet.is_null() {
        unsafe { drop(Box::from_raw(packet)) };
    }
}

/// Validate and measure the canonical encoding.
///
/// # Safety
/// Supply readable initialized fields and arrays for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_encoded_len(fields: *const MqttFields) -> MqttResult {
    unsafe { encode::run(fields, None) }.map_or_else(|e| e, MqttResult::ok)
}

/// Encode directly into the output prefix. Validation or capacity errors leave it unchanged.
///
/// # Safety
/// Supply readable initialized fields and arrays. Output must be initialized,
/// exclusively writable for capacity bytes, and disjoint from all inputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mqttbytes_encode(
    fields: *const MqttFields,
    output: *mut u8,
    capacity: usize,
) -> MqttResult {
    let dest = if capacity == 0 {
        &mut []
    } else if output.is_null() || capacity > isize::MAX as usize {
        return INVALID;
    } else {
        unsafe { slice::from_raw_parts_mut(output, capacity) }
    };
    unsafe { encode::run(fields, Some(dest)) }.map_or_else(|e| e, MqttResult::ok)
}
