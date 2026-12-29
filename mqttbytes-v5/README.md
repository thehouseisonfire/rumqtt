# mqttbytes-v5-next

[![crates.io page](https://img.shields.io/crates/v/mqttbytes-v5-next.svg)](https://crates.io/crates/mqttbytes-v5-next)
[![docs.rs page](https://docs.rs/mqttbytes-v5-next/badge.svg)](https://docs.rs/mqttbytes-v5-next)

`mqttbytes-v5-next` provides the MQTT 5 packet types and byte codec used by
`rumqttc-v5-next`.

The crate has four capability tiers:

- No features: the allocator-free borrowed codec in `borrowed`.
- `alloc`: the existing owned packet API and `bytes` compatibility layer.
- `std` (default): the `alloc` API plus standard-library integration.
- `codec`: the `std` API plus the `tokio-util` framed `Codec`.

`std` implies `alloc`, and `codec` implies `std`.

```rust
use mqttbytes_v5::{QoS, borrowed::{PacketRef, PropertiesRef, PublishRef, decode}};

let packet = PacketRef::Publish(PublishRef {
    dup: false, qos: QoS::AtMostOnce, retain: false,
    topic: "sensor/value", pkid: None, payload: b"42",
    properties: PropertiesRef::empty(),
});
let mut output = [0u8; 64];
let written = packet.encode(&mut output)?;
let (decoded, remainder) = decode(&output[..written], None)?;
assert!(matches!(decoded, PacketRef::Publish(_)) && remainder.is_empty());
# Ok::<(), mqttbytes_v5::Error>(())
```

Property and repeated-payload iterators are validated during decode,
infallible, cloneable, restartable, ordered, and linear per traversal.
Encoding validates and establishes the exact length before writing.

For a peer with a three-byte Maximum Packet Size, use
`DisconnectRef::compact_encoded_len` and `DisconnectRef::encode_compact`.
They omit the empty Property Length and preserve any supplied properties.
The default `PacketRef::encode` keeps its usual wire format regardless of the
destination size.

```rust
use mqttbytes_v5::borrowed::{DisconnectRef, PropertiesRef};

let disconnect = DisconnectRef { reason: 0x82, properties: PropertiesRef::empty() };
let mut out = [0; 3];
let size = disconnect.compact_encoded_len()?;
assert_eq!(disconnect.encode_compact(&mut out)?, size);
assert_eq!(out, [0xe0, 1, 0x82]);
# Ok::<(), mqttbytes_v5::Error>(())
```

Inspection and repeated property iteration do not allocate:

```rust
use mqttbytes_v5::borrowed::{PacketRef, PropertyRef, decode, inspect};

let wire = [0x30, 11, 0, 1, b'a', 7, 0x26, 0, 1, b'k', 0, 1, b'v'];
assert_eq!(inspect(&wire, None)?.frame_len, wire.len());
let (PacketRef::Publish(publish), _) = decode(&wire, None)? else { unreachable!() };
assert!(matches!(publish.properties.iter().next(), Some(PropertyRef::UserProperty("k", "v"))));
assert_eq!(publish.properties.iter().count(), 1); // restartable; another linear scan
# Ok::<(), mqttbytes_v5::Error>(())
```

`encode` is transactional. An empty or one-byte-short destination returns
`Error::InsufficientCapacity { required, available }` without changing it. With
`alloc`, conversion is an explicit allocation step:

```rust
# use mqttbytes_v5::{QoS, borrowed::{PacketRef, PropertiesRef, PublishRef}};
let view = PacketRef::Publish(PublishRef { dup: false, qos: QoS::AtMostOnce,
    retain: false, topic: "a", pkid: None, payload: b"data",
    properties: PropertiesRef::empty() });
let mut short = [0xa5; 2];
let before = short;
assert!(view.encode(&mut short).is_err());
assert_eq!(short, before);
# #[cfg(feature = "alloc")]
# {
let owned = mqttbytes_v5::borrowed::PacketRef::to_owned(view)?;
assert_eq!(owned.packet_type(), view.packet_type());
# }
# Ok::<(), mqttbytes_v5::Error>(())
```

The borrowed packet and all values read from it are tied to the lifetime of
the receive slice. Copy or convert the packet under `alloc` when it needs to
outlive that slice. The owned decoder retains `Bytes` ranges for binary fields
and the PUBLISH topic. `Packet::read` consumes a complete frame before decoding
its body, while header errors and incomplete frames leave the input untouched.
Low-level owned readers that accept a `FixedHeader` expect exactly that frame.
Pass a receive buffer containing several packets to `Packet::read` or
`borrowed::decode` instead.

In MQTT 5, incoming and outgoing size limits count the complete encoded packet.
The maximum MQTT Remaining Length is 268,435,455 bytes. A framed size limit is
checked after the fixed header arrives and before payload buffering.
`Error::InsufficientBytes` reports the minimum number of bytes needed to continue.

For MQTT 5 PUBLISH packets using Payload Format Indicator 1, callers of the
owned encoder are responsible for supplying valid UTF-8. The owned and Tokio
codecs leave application payload bytes unchanged. Call
`Publish::validate_payload_format` on a decoded owned packet to check the
declared format. Borrowed encoding and decoding check it as part of validation.

With `codec`, the owned compatibility model works with Tokio framing:

```rust,ignore
use bytes::BytesMut;
use mqttbytes_v5::v5::Codec;
use tokio_util::codec::Decoder;
let mut codec = Codec { max_incoming_size: Some(1024), max_outgoing_size: Some(1024) };
let packet = codec.decode(&mut BytesMut::from(&[0xc0, 0][..]))?;
```

This crate does not provide networking, an event loop, or broker session
management.
