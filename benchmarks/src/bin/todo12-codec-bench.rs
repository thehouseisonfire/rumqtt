use anyhow::Context;
use bytes::{Bytes, BytesMut};
use clap::{Parser, ValueEnum};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::io::Write;
use std::num::{NonZeroUsize, ParseIntError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tokio_util::codec::{Decoder, Encoder, Framed};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct CountingAllocator;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PEAK_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let size = layout.size() as u64;
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(size, Ordering::Relaxed) + size;
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        let output = unsafe { System.realloc(ptr, old, new_size) };
        if !output.is_null() {
            let old_size = old.size() as u64;
            let new_size = new_size as u64;
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
            let live = if new_size >= old_size {
                LIVE_BYTES.fetch_add(new_size - old_size, Ordering::Relaxed) + new_size - old_size
            } else {
                LIVE_BYTES.fetch_sub(old_size - new_size, Ordering::Relaxed) - (old_size - new_size)
            };
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        output
    }
}

fn parse_iterations(value: &str) -> Result<usize, ParseIntError> {
    value.parse::<NonZeroUsize>().map(NonZeroUsize::get)
}

#[derive(Parser)]
struct Args {
    #[arg(long, value_enum)]
    protocol: Protocol,
    #[arg(long, value_enum)]
    mode: Mode,
    #[arg(long, default_value_t = 20_000, value_parser = parse_iterations)]
    iterations: usize,
    /// Use a PUBLISH-only corpus with this payload size.
    #[arg(long)]
    payload_size: Option<usize>,
    /// Set the byte length of the topic in a PUBLISH-only corpus.
    #[arg(long, requires = "payload_size")]
    topic_size: Option<u16>,
    /// Mark an isolated MQTT 5 PUBLISH payload as UTF-8.
    #[arg(long, requires = "payload_size")]
    text_payload: bool,
    /// Use a SUBSCRIBE with one literal filter of the given byte length.
    #[arg(long, conflicts_with_all = ["payload_size", "repeated"])]
    filter_size: Option<usize>,
    /// Use SUBSCRIBE and PUBLISH frames with repeated fields.
    #[arg(long, conflicts_with = "payload_size")]
    repeated: bool,
    /// Isolate one control packet.
    #[arg(long, value_enum, conflicts_with_all = ["payload_size", "filter_size", "repeated"])]
    control_packet: Option<ControlPacket>,
    /// Limit packet size in the reused-buffer owned encoder.
    #[arg(long)]
    outgoing_limit: Option<u32>,
    /// Measure rejection of one packet that exceeds the outgoing limit.
    #[arg(long, requires = "outgoing_limit")]
    reject_oversized: bool,
    /// Retain decoded packets to measure receive-buffer ownership.
    #[arg(long)]
    retain: bool,
    #[arg(long, default_value_t = 0)]
    sample: usize,
    #[arg(long)]
    output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Protocol {
    V4,
    V5,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum ControlPacket {
    ConnectWithWill,
    ConnAckWithCapabilities,
    ConnAck,
    PingReq,
    PingResp,
    PubAck,
    Unsubscribe,
    SubAck,
    UnsubAck,
    PubAckReasonString,
    DisconnectReasonString,
    PublishWithUserProperties,
}

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    OwnedDecode,
    StandaloneDecode,
    OwnedEncode,
    OwnedEncodeReused,
    FramedDecode,
    FramedEncode,
    StreamDecode,
    StreamEncode,
}

#[derive(Serialize)]
struct Output {
    schema_version: u8,
    protocol: Protocol,
    mode: Mode,
    sample: usize,
    packet_classes: usize,
    payload_size: Option<usize>,
    topic_size: Option<u16>,
    text_payload: bool,
    filter_size: Option<usize>,
    repeated: bool,
    control_packet: Option<ControlPacket>,
    outgoing_limit: Option<u32>,
    reject_oversized: bool,
    retain: bool,
    retained_bytes: u64,
    operations: usize,
    wire_bytes: usize,
    elapsed_ns: u128,
    ns_per_operation: f64,
    operations_per_second: f64,
    allocation_calls: u64,
    allocated_bytes: u64,
    live_bytes_delta: i64,
    peak_live_bytes_delta: u64,
}

fn reset_metrics() -> (u64, u64) {
    ALLOC_CALLS.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    let live = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(live, Ordering::Relaxed);
    (live, live)
}

fn vbi(mut value: usize, output: &mut Vec<u8>) {
    loop {
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value != 0 {
            byte |= 0x80;
        }
        output.push(byte);
        if value == 0 {
            break;
        }
    }
}

const BOUNDARY_TOPIC: &str = "bench/boundary";
const MAX_REMAINING_LENGTH: usize = 268_435_455;
const V5_BOUNDARY_PAYLOADS: [usize; 6] = [0, 64, 110, 111, 16_366, 16_367];
const REPEATED_FIELDS: u8 = 32;
const CONTROL_PUBACK_ID: u16 = 0x1234;

fn publish_topic(size: u16) -> String {
    const PATH: &str = "site/building/floor/room/sensor/reading/";
    let size = usize::from(size);
    let mut topic = PATH.repeat(size.div_ceil(PATH.len()));
    topic.truncate(size);
    topic
}

const fn publish_property_bytes(version: Protocol, text_payload: bool) -> &'static [u8] {
    match (version, text_payload) {
        (Protocol::V4, _) => &[],
        (Protocol::V5, false) => &[0],
        (Protocol::V5, true) => &[2, 1, 1],
    }
}

const fn publish_header_len(version: Protocol, topic_len: usize, text_payload: bool) -> usize {
    2 + topic_len + publish_property_bytes(version, text_payload).len()
}

const fn publish_payload_fits(
    version: Protocol,
    topic_len: usize,
    payload_len: usize,
    text_payload: bool,
) -> bool {
    payload_len <= MAX_REMAINING_LENGTH - publish_header_len(version, topic_len, text_payload)
}

fn publish_frame(
    version: Protocol,
    topic: &str,
    payload_len: usize,
    text_payload: bool,
) -> Vec<u8> {
    let topic = topic.as_bytes();
    let remaining = publish_header_len(version, topic.len(), text_payload) + payload_len;
    let mut output = Vec::with_capacity(1 + 4 + remaining);
    output.push(0x30);
    vbi(remaining, &mut output);
    output.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    output.extend_from_slice(topic);
    output.extend_from_slice(publish_property_bytes(version, text_payload));
    output.resize(output.len() + payload_len, 0x5a);
    output
}

fn v4_corpus() -> Vec<Vec<u8>> {
    let mut frames = vec![
        vec![
            0x10, 0x0f, 0, 4, b'M', b'Q', b'T', b'T', 4, 2, 0, 30, 0, 3, b'c', b'i', b'd',
        ],
        vec![0x20, 2, 0, 0],
        vec![0x30, 4, 0, 1, b'a', b'x'],
        vec![0x40, 2, 0, 1],
        vec![0x50, 2, 0, 1],
        vec![0x62, 2, 0, 1],
        vec![0x70, 2, 0, 1],
        vec![0x82, 6, 0, 1, 0, 1, b'a', 0],
        vec![0x90, 3, 0, 1, 0],
        vec![0xa2, 5, 0, 1, 0, 1, b'a'],
        vec![0xb0, 2, 0, 1],
        vec![0xc0, 0],
        vec![0xd0, 0],
        vec![0xe0, 0],
    ];
    for payload in [0, 64, 111, 112, 16_367, 16_368] {
        frames.push(publish_frame(Protocol::V4, BOUNDARY_TOPIC, payload, false));
    }
    frames
}

fn v5_corpus() -> Vec<Vec<u8>> {
    let mut frames = vec![
        vec![
            0x10, 0x10, 0, 4, b'M', b'Q', b'T', b'T', 5, 2, 0, 30, 0, 0, 3, b'c', b'i', b'd',
        ],
        vec![0x20, 3, 0, 0, 0],
        vec![0x30, 5, 0, 1, b'a', 0, b'x'],
        vec![0x40, 2, 0, 1],
        vec![0x50, 2, 0, 1],
        vec![0x62, 2, 0, 1],
        vec![0x70, 2, 0, 1],
        vec![0x82, 7, 0, 1, 0, 0, 1, b'a', 0],
        vec![0x90, 4, 0, 1, 0, 0],
        vec![0xa2, 6, 0, 1, 0, 0, 1, b'a'],
        vec![0xb0, 4, 0, 1, 0, 0],
        vec![0xc0, 0],
        vec![0xd0, 0],
        vec![0xe0, 0],
        vec![0xf0, 8, 0x18, 6, 0x15, 0, 3, b's', b'c', b'r'],
        vec![
            0x30, 15, 0, 1, b'a', 11, 0x26, 0, 1, b'k', 0, 1, b'v', 0x03, 0, 1, b't',
        ],
    ];
    for payload in V5_BOUNDARY_PAYLOADS {
        frames.push(publish_frame(Protocol::V5, BOUNDARY_TOPIC, payload, false));
    }
    frames
}

fn subscribe_frame(version: Protocol, filter_len: u16, count: usize) -> Vec<u8> {
    let remaining =
        2 + (3 + usize::from(filter_len)) * count + usize::from(matches!(version, Protocol::V5));
    let mut frame = vec![0x82];
    vbi(remaining, &mut frame);
    frame.extend_from_slice(&[0, 1]);
    if matches!(version, Protocol::V5) {
        frame.push(0);
    }
    for _ in 0..count {
        frame.extend_from_slice(&filter_len.to_be_bytes());
        frame.resize(frame.len() + usize::from(filter_len), b'a');
        frame.push(0);
    }
    frame
}

fn unsubscribe_filters() -> impl Iterator<Item = String> {
    (0..16).map(|index| format!("factory/sensor{index:02}"))
}

fn unsubscribe_frame(version: Protocol) -> Vec<u8> {
    let mut body = vec![0, 1];
    if matches!(version, Protocol::V5) {
        body.push(0); // Empty properties section.
    }
    for filter in unsubscribe_filters() {
        body.extend_from_slice(&u16::try_from(filter.len()).unwrap().to_be_bytes());
        body.extend_from_slice(filter.as_bytes());
    }
    control_frame(0xa2, &body)
}

const SUBACK_CODES: [u8; 4] = [0, 1, 2, 128];
const UNSUBACK_CODES: [u8; 4] = [0, 17, 128, 135];
const V4_SUBACK_GROUPS: usize = 128;
const V5_ACK_GROUPS: usize = 8;
const REASON_STRING_LEN: u16 = 256;
const LARGE_USER_PROPERTY_LEN: u16 = 32_768;
const LARGE_USER_PROPERTY_PAIRS: usize = 4;

fn control_frame(first: u8, body: &[u8]) -> Vec<u8> {
    let mut frame = vec![first];
    vbi(body.len(), &mut frame);
    frame.extend_from_slice(body);
    frame
}

fn suback_frame(version: Protocol) -> Vec<u8> {
    let mut body = vec![0, 1];
    let groups = match version {
        Protocol::V4 => V4_SUBACK_GROUPS,
        Protocol::V5 => {
            body.push(0);
            V5_ACK_GROUPS
        }
    };
    body.extend_from_slice(&SUBACK_CODES.repeat(groups));
    control_frame(0x90, &body)
}

fn reason_string_frame(first: u8, mut body: Vec<u8>) -> Vec<u8> {
    vbi(3 + usize::from(REASON_STRING_LEN), &mut body);
    body.push(0x1f);
    body.extend_from_slice(&REASON_STRING_LEN.to_be_bytes());
    body.resize(body.len() + usize::from(REASON_STRING_LEN), b'a');
    control_frame(first, &body)
}

fn publish_with_user_properties_frame() -> Vec<u8> {
    let mut body = vec![0, 1, b'a'];
    body.extend(user_property_section(
        LARGE_USER_PROPERTY_LEN,
        LARGE_USER_PROPERTY_LEN,
        LARGE_USER_PROPERTY_PAIRS,
    ));
    control_frame(0x30, &body)
}

fn user_property_section(key_len: u16, value_len: u16, count: usize) -> Vec<u8> {
    let mut property = vec![0x26];
    for (len, byte) in [(key_len, b'k'), (value_len, b'v')] {
        property.extend_from_slice(&len.to_be_bytes());
        property.resize(property.len() + usize::from(len), byte);
    }
    let mut section = Vec::new();
    vbi(count * property.len(), &mut section);
    for _ in 0..count {
        section.extend_from_slice(&property);
    }
    section
}

fn read_packets<T>(
    frames: &[Vec<u8>],
    mut read: impl FnMut(&mut BytesMut) -> anyhow::Result<T>,
) -> anyhow::Result<Vec<T>> {
    let mut packets = Vec::with_capacity(frames.len());
    for (index, wire) in frames.iter().enumerate() {
        packets.push(
            read(&mut BytesMut::from(wire.as_slice()))
                .with_context(|| format!("invalid corpus frame {index}"))?,
        );
    }
    Ok(packets)
}

fn measure_reused<T>(
    args: &Args,
    frames: &[Vec<u8>],
    packets: &[T],
    mut write: impl FnMut(&T, &mut BytesMut) -> anyhow::Result<usize>,
) -> anyhow::Result<(usize, usize, u64)> {
    let mut output = BytesMut::with_capacity(frames.iter().map(Vec::len).max().unwrap_or(0));
    let mut bytes = 0;
    for _ in 0..args.iterations {
        for packet in packets {
            output.clear();
            write(black_box(packet), black_box(&mut output))?;
            bytes += output.len();
        }
    }
    Ok((packets.len() * args.iterations, bytes, 0))
}

fn repeat_corpus(protocol: Protocol) -> Vec<Vec<u8>> {
    fn frame(first: u8, body: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        vbi(body.len(), &mut frame);
        frame.extend_from_slice(body);
        frame
    }

    let mut subscribe = vec![0, 1];
    let mut publish = vec![0, 1, b'a'];
    if matches!(protocol, Protocol::V5) {
        let mut user = Vec::new();
        for _ in 0..REPEATED_FIELDS {
            user.extend_from_slice(b"\x26\x00\x01k\x00\x01v");
        }
        vbi(user.len(), &mut subscribe);
        subscribe.extend_from_slice(&user);
        for id in 1..=REPEATED_FIELDS {
            user.extend_from_slice(&[0x0b, id]);
        }
        vbi(user.len(), &mut publish);
        publish.extend_from_slice(&user);
    }
    for _ in 0..REPEATED_FIELDS {
        subscribe.extend_from_slice(b"\x00\x07bench/+\x00");
    }
    publish.extend_from_slice(b"data");
    vec![frame(0x82, &subscribe), frame(0x30, &publish)]
}

fn v5_encode_packets(args: &Args) -> Vec<rumqttc_v5::mqttbytes::v5::Packet> {
    use rumqttc_v5::mqttbytes::QoS;
    use rumqttc_v5::mqttbytes::v5::{
        Auth, AuthProperties, AuthReasonCode, ConnAck, ConnAckProperties, Connect, ConnectAuth,
        ConnectProperties, ConnectReturnCode, Disconnect, DisconnectProperties,
        DisconnectReasonCode, LastWill, LastWillProperties, Packet, PubAck, PubAckProperties,
        PubComp, PubRec, PubRel, Publish, PublishProperties, SubAck, Subscribe, SubscribeFilter,
        SubscribeProperties, SubscribeReasonCode, UnsubAck, UnsubAckReason, Unsubscribe,
    };

    if let Some(packet) = args.control_packet {
        return vec![match packet {
            ControlPacket::ConnectWithWill => Packet::Connect(
                Connect {
                    keep_alive: 45,
                    client_id: "sensor-gateway-1".into(),
                    clean_start: true,
                    properties: Some(ConnectProperties {
                        session_expiry_interval: Some(1800),
                        receive_maximum: Some(64),
                        max_packet_size: Some(65_536),
                        topic_alias_max: Some(16),
                        request_response_info: Some(0),
                        request_problem_info: Some(1),
                        user_properties: vec![("instance".into(), "gateway".into())],
                        ..ConnectProperties::new()
                    }),
                },
                Some(LastWill::new(
                    "sensors/temperature/availability",
                    b"offline".to_vec(),
                    QoS::AtLeastOnce,
                    true,
                    Some(LastWillProperties {
                        delay_interval: Some(5),
                        payload_format_indicator: Some(1),
                        message_expiry_interval: Some(300),
                        content_type: Some("text/plain".into()),
                        response_topic: None,
                        correlation_data: None,
                        user_properties: Vec::new(),
                    }),
                )),
                ConnectAuth::None,
            ),
            ControlPacket::ConnAck | ControlPacket::ConnAckWithCapabilities => {
                Packet::ConnAck(ConnAck {
                    session_present: false,
                    code: ConnectReturnCode::Success,
                    properties: matches!(packet, ControlPacket::ConnAckWithCapabilities).then(
                        || ConnAckProperties {
                            session_expiry_interval: Some(1800),
                            receive_max: Some(64),
                            max_qos: Some(1),
                            retain_available: Some(1),
                            max_packet_size: Some(65_536),
                            assigned_client_identifier: None,
                            topic_alias_max: Some(16),
                            reason_string: None,
                            user_properties: Vec::new(),
                            wildcard_subscription_available: Some(1),
                            subscription_identifiers_available: Some(1),
                            shared_subscription_available: Some(1),
                            server_keep_alive: Some(45),
                            response_information: None,
                            server_reference: None,
                            authentication_method: None,
                            authentication_data: None,
                        },
                    ),
                })
            }
            ControlPacket::PingReq => Packet::PingReq,
            ControlPacket::PingResp => Packet::PingResp,
            ControlPacket::PubAck => Packet::PubAck(PubAck::new(CONTROL_PUBACK_ID, None)),
            ControlPacket::Unsubscribe => Packet::Unsubscribe(Unsubscribe {
                pkid: 1,
                filters: unsubscribe_filters().collect(),
                properties: None,
            }),
            ControlPacket::SubAck => Packet::SubAck(SubAck {
                pkid: 1,
                return_codes: [
                    SubscribeReasonCode::Success(QoS::AtMostOnce),
                    SubscribeReasonCode::Success(QoS::AtLeastOnce),
                    SubscribeReasonCode::Success(QoS::ExactlyOnce),
                    SubscribeReasonCode::Unspecified,
                ]
                .repeat(V5_ACK_GROUPS),
                properties: None,
            }),
            ControlPacket::UnsubAck => Packet::UnsubAck(UnsubAck {
                pkid: 1,
                reasons: [
                    UnsubAckReason::Success,
                    UnsubAckReason::NoSubscriptionExisted,
                    UnsubAckReason::UnspecifiedError,
                    UnsubAckReason::NotAuthorized,
                ]
                .repeat(V5_ACK_GROUPS),
                properties: None,
            }),
            ControlPacket::PubAckReasonString => Packet::PubAck(PubAck::new(
                1,
                Some(PubAckProperties {
                    reason_string: Some("a".repeat(REASON_STRING_LEN.into())),
                    user_properties: Vec::new(),
                }),
            )),
            ControlPacket::DisconnectReasonString => Packet::Disconnect(Disconnect {
                reason_code: DisconnectReasonCode::UnspecifiedError,
                properties: Some(DisconnectProperties {
                    session_expiry_interval: None,
                    reason_string: Some("a".repeat(REASON_STRING_LEN.into())),
                    user_properties: Vec::new(),
                    server_reference: None,
                }),
            }),
            ControlPacket::PublishWithUserProperties => Packet::Publish(Publish::new(
                "a",
                QoS::AtMostOnce,
                Bytes::new(),
                Some(PublishProperties {
                    user_properties: (0..LARGE_USER_PROPERTY_PAIRS)
                        .map(|_| {
                            let len = usize::from(LARGE_USER_PROPERTY_LEN);
                            ("k".repeat(len), "v".repeat(len))
                        })
                        .collect(),
                    ..PublishProperties::default()
                }),
            )),
        }];
    }

    let qos = QoS::AtMostOnce;
    let text_properties = args.text_payload.then(|| PublishProperties {
        payload_format_indicator: Some(1),
        ..PublishProperties::default()
    });
    let boundary_publish = |size| {
        let topic = args.topic_size.map(publish_topic);
        Packet::Publish(Publish::new(
            topic.as_deref().unwrap_or(BOUNDARY_TOPIC),
            qos,
            vec![0x5a; size],
            text_properties.clone(),
        ))
    };
    let subscribe = |path: String| {
        Packet::Subscribe(Subscribe {
            pkid: 1,
            filters: vec![SubscribeFilter::new(path, qos)],
            properties: None,
        })
    };

    if let Some(size) = args.payload_size {
        return vec![boundary_publish(size)];
    }
    if let Some(size) = args.filter_size {
        return vec![subscribe("a".repeat(size))];
    }
    if args.repeated {
        let user_properties: Vec<_> = (0..REPEATED_FIELDS)
            .map(|_| ("k".to_owned(), "v".to_owned()))
            .collect();
        return vec![
            Packet::Subscribe(Subscribe {
                pkid: 1,
                filters: (0..REPEATED_FIELDS)
                    .map(|_| SubscribeFilter::new("bench/+", qos))
                    .collect(),
                properties: Some(SubscribeProperties {
                    id: None,
                    user_properties: user_properties.clone(),
                }),
            }),
            Packet::Publish(Publish::new(
                "a",
                qos,
                Bytes::from_static(b"data"),
                Some(PublishProperties {
                    user_properties,
                    subscription_identifiers: (1..=usize::from(REPEATED_FIELDS)).collect(),
                    ..PublishProperties::default()
                }),
            )),
        ];
    }

    let mut packets = vec![
        Packet::Connect(
            Connect {
                keep_alive: 30,
                client_id: "cid".to_owned(),
                clean_start: true,
                properties: None,
            },
            None,
            ConnectAuth::None,
        ),
        Packet::ConnAck(ConnAck {
            session_present: false,
            code: ConnectReturnCode::Success,
            properties: None,
        }),
        Packet::Publish(Publish::new("a", qos, Bytes::from_static(b"x"), None)),
        Packet::PubAck(PubAck::new(1, None)),
        Packet::PubRec(PubRec::new(1, None)),
        Packet::PubRel(PubRel::new(1, None)),
        Packet::PubComp(PubComp::new(1, None)),
        subscribe("a".to_owned()),
        Packet::SubAck(SubAck {
            pkid: 1,
            return_codes: vec![SubscribeReasonCode::Success(qos)],
            properties: None,
        }),
        Packet::Unsubscribe(Unsubscribe {
            pkid: 1,
            filters: vec!["a".to_owned()],
            properties: None,
        }),
        Packet::UnsubAck(UnsubAck {
            pkid: 1,
            reasons: vec![UnsubAckReason::Success],
            properties: None,
        }),
        Packet::PingReq,
        Packet::PingResp,
        Packet::Disconnect(Disconnect::new(DisconnectReasonCode::NormalDisconnection)),
        Packet::Auth(Auth::new(
            AuthReasonCode::Continue,
            Some(AuthProperties {
                method: Some("scr".to_owned()),
                ..AuthProperties::default()
            }),
        )),
        Packet::Publish(Publish::new(
            "a",
            qos,
            Bytes::new(),
            Some(PublishProperties {
                user_properties: vec![("k".to_owned(), "v".to_owned())],
                content_type: Some("t".to_owned()),
                ..PublishProperties::default()
            }),
        )),
    ];
    packets.extend(V5_BOUNDARY_PAYLOADS.into_iter().map(boundary_publish));
    packets
}

fn repeated_stream(frames: &[Vec<u8>], iterations: usize) -> BytesMut {
    let one_pass: usize = frames.iter().map(Vec::len).sum();
    let mut stream = BytesMut::with_capacity(one_pass * iterations);
    for _ in 0..iterations {
        for frame in frames {
            stream.extend_from_slice(frame);
        }
    }
    stream
}

fn v4_encode_packets(
    args: &Args,
    frames: &[Vec<u8>],
) -> anyhow::Result<Vec<rumqttc_v4::mqttbytes::v4::Packet>> {
    use rumqttc_v4::mqttbytes::QoS;
    use rumqttc_v4::mqttbytes::v4::{Packet, SubAck, SubscribeReasonCode, Unsubscribe};
    let packet = match args.control_packet {
        Some(ControlPacket::Unsubscribe) => Packet::Unsubscribe(Unsubscribe {
            pkid: 1,
            topics: unsubscribe_filters().collect(),
        }),
        Some(ControlPacket::SubAck) => Packet::SubAck(SubAck::new(
            1,
            [
                SubscribeReasonCode::Success(QoS::AtMostOnce),
                SubscribeReasonCode::Success(QoS::AtLeastOnce),
                SubscribeReasonCode::Success(QoS::ExactlyOnce),
                SubscribeReasonCode::Failure,
            ]
            .repeat(V4_SUBACK_GROUPS),
        )),
        _ => return read_packets(frames, |input| Ok(Packet::read(input, usize::MAX)?)),
    };
    Ok(vec![packet])
}

fn measure_v4(args: &Args, frames: &[Vec<u8>]) -> anyhow::Result<(usize, usize, u64)> {
    use rumqttc_v4::mqttbytes::Error;
    use rumqttc_v4::mqttbytes::v4::{Codec, Packet};
    let operations = frames.len() * args.iterations;
    match args.mode {
        Mode::StandaloneDecode => {
            let wire = Bytes::copy_from_slice(&frames[0]);
            let header = rumqttc_v4::mqttbytes::check(wire.iter(), usize::MAX)?;
            if matches!(args.control_packet, Some(ControlPacket::PubAck)) {
                for _ in 0..operations {
                    black_box(rumqttc_v4::PubAck::read(header, wire.clone())?);
                }
            } else {
                for _ in 0..operations {
                    black_box(rumqttc_v4::Subscribe::read(header, wire.clone())?);
                }
            }
            Ok((operations, 0, 0))
        }
        Mode::OwnedEncodeReused => {
            let limit = args
                .outgoing_limit
                .map_or(usize::MAX, |limit| limit as usize);
            let packets = v4_encode_packets(args, frames)?;
            if args.reject_oversized {
                measure_reused(args, frames, &packets, |packet, output| {
                    let result = packet.write(output, limit);
                    anyhow::ensure!(
                        matches!(result, Err(Error::OutgoingPacketTooLarge { pkt_size, max })
                            if pkt_size == frames[0].len() && max == limit)
                            && output.is_empty(),
                        "expected unchanged output and an outgoing size error, got {result:?}",
                    );
                    Ok(0)
                })
            } else {
                measure_reused(args, frames, &packets, |packet, output| {
                    Ok(packet.write(output, limit)?)
                })
            }
        }
        Mode::StreamDecode => stream_decode(
            args,
            frames,
            Codec {
                max_incoming_size: usize::MAX,
                max_outgoing_size: usize::MAX,
            },
        ),
        Mode::StreamEncode => {
            let codec = Codec {
                max_incoming_size: usize::MAX,
                max_outgoing_size: usize::MAX,
            };
            let packets = v4_encode_packets(args, frames)?;
            stream_encode(args, frames, &packets, codec)
        }
        Mode::OwnedDecode => {
            let mut stream = repeated_stream(frames, args.iterations);
            let mut retained = args.retain.then(|| Vec::with_capacity(operations));
            for _ in 0..operations {
                let packet = black_box(Packet::read(&mut stream, usize::MAX)?);
                if let Some(packets) = &mut retained {
                    packets.push(packet);
                }
            }
            drop(stream);
            let live = retained
                .as_ref()
                .map_or(0, |_| LIVE_BYTES.load(Ordering::Relaxed));
            black_box(retained);
            Ok((operations, 0, live))
        }
        Mode::FramedDecode => {
            let mut stream = repeated_stream(frames, args.iterations);
            let mut codec = Codec {
                max_incoming_size: usize::MAX,
                max_outgoing_size: usize::MAX,
            };
            let mut retained = args.retain.then(|| Vec::with_capacity(operations));
            for _ in 0..operations {
                let packet = black_box(codec.decode(&mut stream)?.expect("complete frame"));
                if let Some(packets) = &mut retained {
                    packets.push(packet);
                }
            }
            drop(stream);
            let live = retained
                .as_ref()
                .map_or(0, |_| LIVE_BYTES.load(Ordering::Relaxed));
            black_box(retained);
            Ok((operations, 0, live))
        }
        Mode::OwnedEncode | Mode::FramedEncode => {
            let packets = v4_encode_packets(args, frames)?;
            let capacity = frames.iter().map(Vec::len).sum::<usize>() * args.iterations;
            let mut output = BytesMut::with_capacity(capacity);
            if matches!(args.mode, Mode::OwnedEncode) {
                for _ in 0..args.iterations {
                    for packet in &packets {
                        packet.write(&mut output, usize::MAX)?;
                    }
                }
            } else {
                let mut codec = Codec {
                    max_incoming_size: usize::MAX,
                    max_outgoing_size: usize::MAX,
                };
                for _ in 0..args.iterations {
                    for packet in &packets {
                        codec.encode(packet.clone(), &mut output)?;
                    }
                }
            }
            black_box(&output);
            Ok((packets.len() * args.iterations, output.len(), 0))
        }
    }
}

fn measure_v5(args: &Args, frames: &[Vec<u8>]) -> anyhow::Result<(usize, usize, u64)> {
    use rumqttc_v5::mqttbytes::Error;
    use rumqttc_v5::mqttbytes::v5::{Codec, Packet};
    let operations = frames.len() * args.iterations;
    match args.mode {
        Mode::StandaloneDecode => {
            let wire = Bytes::copy_from_slice(&frames[0]);
            if matches!(args.control_packet, Some(ControlPacket::PubAck)) {
                let header = rumqttc_v5::mqttbytes::check(wire.iter(), None)?;
                for _ in 0..operations {
                    black_box(rumqttc_v5::PubAck::read(header, wire.clone())?);
                }
            } else {
                for _ in 0..operations {
                    black_box(rumqttc_v5::PublishProperties::read(&mut wire.clone())?);
                }
            }
            Ok((operations, 0, 0))
        }
        Mode::OwnedEncodeReused => {
            let packets = v5_encode_packets(args);
            let limit = args.outgoing_limit;
            if args.reject_oversized {
                let size = u32::try_from(frames[0].len())?;
                measure_reused(args, frames, &packets, |packet, output| {
                    let result = packet.write(output, limit);
                    anyhow::ensure!(
                        matches!(result, Err(Error::OutgoingPacketTooLarge { pkt_size, max })
                            if pkt_size == size && Some(max) == limit)
                            && output.is_empty(),
                        "expected unchanged output and an outgoing size error, got {result:?}",
                    );
                    Ok(0)
                })
            } else {
                measure_reused(args, frames, &packets, |packet, output| {
                    Ok(packet.write(output, limit)?)
                })
            }
        }
        Mode::StreamDecode => stream_decode(
            args,
            frames,
            Codec {
                max_incoming_size: None,
                max_outgoing_size: None,
            },
        ),
        Mode::StreamEncode => stream_encode(
            args,
            frames,
            &v5_encode_packets(args),
            Codec {
                max_incoming_size: None,
                max_outgoing_size: None,
            },
        ),
        Mode::OwnedDecode => {
            let mut stream = repeated_stream(frames, args.iterations);
            let mut retained = args.retain.then(|| Vec::with_capacity(operations));
            for _ in 0..operations {
                let packet = black_box(Packet::read(&mut stream, None)?);
                if let Some(packets) = &mut retained {
                    packets.push(packet);
                }
            }
            drop(stream);
            let live = retained
                .as_ref()
                .map_or(0, |_| LIVE_BYTES.load(Ordering::Relaxed));
            black_box(retained);
            Ok((operations, 0, live))
        }
        Mode::FramedDecode => {
            let mut stream = repeated_stream(frames, args.iterations);
            let mut codec = Codec {
                max_incoming_size: None,
                max_outgoing_size: None,
            };
            let mut retained = args.retain.then(|| Vec::with_capacity(operations));
            for _ in 0..operations {
                let packet = black_box(codec.decode(&mut stream)?.expect("complete frame"));
                if let Some(packets) = &mut retained {
                    packets.push(packet);
                }
            }
            drop(stream);
            let live = retained
                .as_ref()
                .map_or(0, |_| LIVE_BYTES.load(Ordering::Relaxed));
            black_box(retained);
            Ok((operations, 0, live))
        }
        Mode::OwnedEncode | Mode::FramedEncode => {
            let packets = v5_encode_packets(args);
            let capacity = frames.iter().map(Vec::len).sum::<usize>() * args.iterations;
            let mut output = BytesMut::with_capacity(capacity);
            if matches!(args.mode, Mode::OwnedEncode) {
                for _ in 0..args.iterations {
                    for packet in &packets {
                        packet.write(&mut output, None)?;
                    }
                }
            } else {
                let mut codec = Codec {
                    max_incoming_size: None,
                    max_outgoing_size: None,
                };
                for _ in 0..args.iterations {
                    for packet in &packets {
                        codec.encode(packet.clone(), &mut output)?;
                    }
                }
            }
            black_box(&output);
            Ok((packets.len() * args.iterations, output.len(), 0))
        }
    }
}

// Drive the same Tokio Framed state machine used by the clients. The memory
// transport keeps the measurement independent of a broker and network I/O.
fn stream_decode<C: Decoder + Unpin>(
    args: &Args,
    frames: &[Vec<u8>],
    codec: C,
) -> anyhow::Result<(usize, usize, u64)>
where
    C::Error: std::error::Error + Send + Sync + 'static,
{
    let operations = frames.len() * args.iterations;
    let stream = repeated_stream(frames, args.iterations);
    let mut framed = Framed::new(stream.as_ref(), codec);
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let mut retained = args.retain.then(|| Vec::with_capacity(operations));

    runtime.block_on(async {
        for _ in 0..operations {
            let packet = black_box(framed.next().await.expect("complete frame")?);
            if let Some(packets) = &mut retained {
                packets.push(packet);
            }
        }
        anyhow::Ok(())
    })?;

    drop(framed);
    drop(stream);
    drop(runtime);
    let live = retained
        .as_ref()
        .map_or(0, |_| LIVE_BYTES.load(Ordering::Relaxed));
    black_box(retained);
    Ok((operations, 0, live))
}

fn stream_encode<T: Clone, C: Encoder<T> + Unpin>(
    args: &Args,
    frames: &[Vec<u8>],
    packets: &[T],
    codec: C,
) -> anyhow::Result<(usize, usize, u64)>
where
    C::Error: std::error::Error + Send + Sync + 'static,
{
    let capacity = frames.iter().map(Vec::len).sum::<usize>() * args.iterations;
    let mut framed = Framed::new(Vec::with_capacity(capacity), codec);
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    runtime.block_on(async {
        for _ in 0..args.iterations {
            for packet in packets {
                framed.feed(packet.clone()).await?;
            }
        }
        framed.flush().await?;
        anyhow::Ok(())
    })?;
    Ok((
        packets.len() * args.iterations,
        black_box(framed.into_inner()).len(),
        0,
    ))
}

fn wire_frames(args: &Args) -> anyhow::Result<Vec<Vec<u8>>> {
    anyhow::ensure!(
        !args.text_payload || matches!(args.protocol, Protocol::V5),
        "text indicator requires MQTT 5"
    );
    if matches!(args.mode, Mode::StandaloneDecode) {
        anyhow::ensure!(
            matches!(args.control_packet, None | Some(ControlPacket::PubAck))
                && args.payload_size.is_none()
                && args.filter_size.is_none()
                && !args.repeated
                && !args.retain,
            "standalone-decode supports the default corpus or --control-packet pub-ack"
        );
    }
    let frames = if matches!(args.mode, Mode::StandaloneDecode) && args.control_packet.is_none() {
        vec![match args.protocol {
            Protocol::V4 => subscribe_frame(Protocol::V4, 4096, usize::from(REPEATED_FIELDS)),
            Protocol::V5 => user_property_section(1, 4096, usize::from(REPEATED_FIELDS)),
        }]
    } else if let Some(packet) = args.control_packet {
        let [high, low] = CONTROL_PUBACK_ID.to_be_bytes();
        vec![match packet {
            ControlPacket::ConnectWithWill
            | ControlPacket::ConnAckWithCapabilities
            | ControlPacket::ConnAck => {
                anyhow::ensure!(
                    matches!(args.protocol, Protocol::V5),
                    "handshake corpus requires MQTT 5"
                );
                match packet {
                    ControlPacket::ConnectWithWill => b"\x10\x8a\x01\0\x04MQTT\x05\x2e\0-(\
                        \x11\0\0\x07\x08\x21\0\x40\x27\0\x01\0\0\x22\0\x10\x19\0\x17\x01\
                        \x26\0\x08instance\0\x07gateway\0\x10sensor-gateway-1\x19\
                        \x18\0\0\0\x05\x01\x01\x02\0\0\x01\x2c\x03\0\x0atext/plain\
                        \0\x20sensors/temperature/availability\0\x07offline"
                        .to_vec(),
                    ControlPacket::ConnAckWithCapabilities => b"\x20\x20\0\0\x1d\
                        \x11\0\0\x07\x08\x21\0\x40\x24\x01\x25\x01\x27\0\x01\0\0\x22\0\x10\
                        \x28\x01\x29\x01\x2a\x01\x13\0-"
                        .to_vec(),
                    _ => b"\x20\x03\0\0\0".to_vec(),
                }
            }
            ControlPacket::PingReq => vec![0xc0, 0],
            ControlPacket::PingResp => vec![0xd0, 0],
            ControlPacket::PubAck => vec![0x40, 2, high, low],
            ControlPacket::Unsubscribe => unsubscribe_frame(args.protocol),
            ControlPacket::SubAck => suback_frame(args.protocol),
            ControlPacket::UnsubAck if matches!(args.protocol, Protocol::V5) => {
                let mut body = vec![0, 1, 0];
                body.extend_from_slice(&UNSUBACK_CODES.repeat(V5_ACK_GROUPS));
                control_frame(0xb0, &body)
            }
            ControlPacket::UnsubAck => vec![0xb0, 2, 0, 1],
            ControlPacket::PubAckReasonString | ControlPacket::DisconnectReasonString => {
                anyhow::ensure!(
                    matches!(args.protocol, Protocol::V5),
                    "Reason String requires MQTT 5"
                );
                if matches!(packet, ControlPacket::PubAckReasonString) {
                    reason_string_frame(0x40, vec![0, 1, 0])
                } else {
                    reason_string_frame(0xe0, vec![0x80])
                }
            }
            ControlPacket::PublishWithUserProperties => {
                anyhow::ensure!(
                    matches!(args.protocol, Protocol::V5),
                    "User Properties require MQTT 5"
                );
                publish_with_user_properties_frame()
            }
        }]
    } else if let Some(size) = args.payload_size {
        anyhow::ensure!(args.topic_size != Some(0), "topic cannot be empty");
        let topic = args.topic_size.map(publish_topic);
        let topic = topic.as_deref().unwrap_or(BOUNDARY_TOPIC);
        anyhow::ensure!(
            publish_payload_fits(args.protocol, topic.len(), size, args.text_payload),
            "payload exceeds MQTT limit"
        );
        vec![publish_frame(args.protocol, topic, size, args.text_payload)]
    } else if let Some(filter_len) = args.filter_size {
        let filter_len = u16::try_from(filter_len).context("filter exceeds MQTT length limit")?;
        anyhow::ensure!(filter_len != 0, "filter cannot be empty");
        vec![subscribe_frame(args.protocol, filter_len, 1)]
    } else if args.repeated {
        repeat_corpus(args.protocol)
    } else {
        match args.protocol {
            Protocol::V4 => v4_corpus(),
            Protocol::V5 => v5_corpus(),
        }
    };
    Ok(frames)
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let frames = wire_frames(&args)?;
    if let Some(limit) = args.outgoing_limit {
        anyhow::ensure!(
            matches!(args.mode, Mode::OwnedEncodeReused),
            "outgoing limit requires owned-encode-reused"
        );
        anyhow::ensure!(
            !args.reject_oversized || (frames.len() == 1 && frames[0].len() > limit as usize),
            "rejection requires a single frame larger than the outgoing limit"
        );
    }
    let wire_bytes = frames.iter().map(Vec::len).sum::<usize>() * args.iterations;
    let live_before = LIVE_BYTES.load(Ordering::Relaxed);
    let _ = reset_metrics();
    let started = Instant::now();
    let (operations, encoded_bytes, retained) = match args.protocol {
        Protocol::V4 => measure_v4(&args, &frames)?,
        Protocol::V5 => measure_v5(&args, &frames)?,
    };
    let elapsed = started.elapsed();
    let live_after = LIVE_BYTES.load(Ordering::Relaxed);
    let peak = PEAK_BYTES.load(Ordering::Relaxed);
    let output = Output {
        schema_version: 6,
        protocol: args.protocol,
        mode: args.mode,
        sample: args.sample,
        packet_classes: frames.len(),
        payload_size: args.payload_size,
        topic_size: args.topic_size,
        text_payload: args.text_payload,
        filter_size: args.filter_size,
        repeated: args.repeated,
        control_packet: args.control_packet,
        outgoing_limit: args.outgoing_limit,
        reject_oversized: args.reject_oversized,
        retain: args.retain,
        retained_bytes: retained.saturating_sub(live_before),
        operations,
        wire_bytes: match args.mode {
            Mode::OwnedDecode
            | Mode::StandaloneDecode
            | Mode::FramedDecode
            | Mode::StreamDecode => wire_bytes,
            Mode::OwnedEncode
            | Mode::OwnedEncodeReused
            | Mode::FramedEncode
            | Mode::StreamEncode => encoded_bytes,
        },
        elapsed_ns: elapsed.as_nanos(),
        ns_per_operation: elapsed.as_nanos() as f64 / operations as f64,
        operations_per_second: operations as f64 / elapsed.as_secs_f64(),
        allocation_calls: ALLOC_CALLS.load(Ordering::Relaxed),
        allocated_bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        live_bytes_delta: live_after as i64 - live_before as i64,
        peak_live_bytes_delta: peak.saturating_sub(live_before),
    };
    let json = serde_json::to_string(&output)?;
    if let Some(path) = args.output {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{json}")?;
    } else {
        println!("{json}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Args, BytesMut, Parser, Protocol, publish_payload_fits, v4_encode_packets,
        v5_encode_packets, wire_frames,
    };

    #[test]
    fn iterations_must_be_positive() {
        let parse = |iterations| {
            Args::try_parse_from([
                "benchmark",
                "--protocol",
                "v5",
                "--mode",
                "owned-decode",
                "--iterations",
                iterations,
            ])
        };
        assert!(parse("0").is_err());
        assert_eq!(parse("1").unwrap().iterations, 1);
    }

    #[test]
    fn publish_payload_cap_matches_remaining_length_for_each_wire_format() {
        for (protocol, text_payload, max_payload) in [
            (Protocol::V4, false, 268_435_452),
            (Protocol::V5, false, 268_435_451),
            (Protocol::V5, true, 268_435_449),
        ] {
            assert!(publish_payload_fits(protocol, 1, max_payload, text_payload));
            assert!(!publish_payload_fits(
                protocol,
                1,
                max_payload + 1,
                text_payload
            ));
        }
    }

    #[test]
    fn v4_owned_encode_inputs_match_the_wire_corpus() {
        for packet in ["unsubscribe", "sub-ack"] {
            let args = Args::parse_from([
                "benchmark",
                "--protocol",
                "v4",
                "--mode",
                "owned-encode",
                "--control-packet",
                packet,
            ]);
            let frames = wire_frames(&args).unwrap();
            let packets = v4_encode_packets(&args, &frames).unwrap();
            let mut output = BytesMut::new();
            assert_eq!(
                packets[0].write(&mut output, usize::MAX).unwrap(),
                frames[0].len()
            );
            assert_eq!(output.as_ref(), frames[0]);
        }
    }

    #[test]
    fn v5_owned_encode_inputs_match_the_wire_corpus() {
        let cases: &[&[&str]] = &[
            &[],
            &["--repeated"],
            &["--filter-size", "512"],
            &["--payload-size", "64"],
            &["--payload-size", "3", "--topic-size", "16"],
            &["--payload-size", "3", "--topic-size", "128"],
            &["--payload-size", "16384", "--text-payload"],
            &["--payload-size", "2097132", "--text-payload"],
            &["--control-packet", "connect-with-will"],
            &["--control-packet", "conn-ack-with-capabilities"],
            &["--control-packet", "conn-ack"],
            &["--control-packet", "ping-req"],
            &["--control-packet", "ping-resp"],
            &["--control-packet", "pub-ack"],
            &["--control-packet", "unsubscribe"],
            &["--control-packet", "sub-ack"],
            &["--control-packet", "unsub-ack"],
            &["--control-packet", "pub-ack-reason-string"],
            &["--control-packet", "disconnect-reason-string"],
            &["--control-packet", "publish-with-user-properties"],
        ];
        for case in cases {
            let args = Args::parse_from(
                ["benchmark", "--protocol", "v5", "--mode", "owned-encode"]
                    .into_iter()
                    .chain(case.iter().copied()),
            );
            let frames = wire_frames(&args).unwrap();
            let packets = v5_encode_packets(&args);
            assert_eq!(packets.len(), frames.len());
            for (packet, frame) in packets.iter().zip(frames) {
                let mut output = BytesMut::new();
                assert_eq!(packet.write(&mut output, None).unwrap(), frame.len());
                assert_eq!(output.as_ref(), frame);
            }
        }
    }
}
