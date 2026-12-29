# mqttbytes-v4-next

[![crates.io page](https://img.shields.io/crates/v/mqttbytes-v4-next.svg)](https://crates.io/crates/mqttbytes-v4-next)
[![docs.rs page](https://docs.rs/mqttbytes-v4-next/badge.svg)](https://docs.rs/mqttbytes-v4-next)

`mqttbytes-v4-next` provides the MQTT 3.1.1 packet types and byte codec used by
`rumqttc-v4-next`.

The crate has four capability tiers:

- No features: the allocator-free borrowed codec in `borrowed`.
- `alloc`: the existing owned packet API and `bytes` compatibility layer.
- `std` (default): the `alloc` API plus standard-library integration.
- `codec`: the `std` API plus the `tokio-util` framed `Codec`.

`std` implies `alloc`, and `codec` implies `std`.

```rust
use mqttbytes_v4::{QoS, borrowed::{PacketRef, PublishRef, decode}};

let packet = PacketRef::Publish(PublishRef {
    dup: false, qos: QoS::AtMostOnce, retain: false,
    topic: "sensor/value", pkid: None, payload: b"42",
});
let mut output = [0u8; 64];
let written = packet.encode(&mut output)?;
let (decoded, remainder) = decode(&output[..written], 64)?;
assert!(matches!(decoded, PacketRef::Publish(_)) && remainder.is_empty());
# Ok::<(), mqttbytes_v4::Error>(())
```

Decoding validates the complete first frame. Repeated-field iterators are
infallible, cloneable, restartable, preserve wire order, and cost linear time
per traversal. Encoding validates and sizes before modifying the destination.

Inspecting and iterating a subscription does not allocate:

```rust
use mqttbytes_v4::borrowed::{PacketRef, decode, inspect};

let wire = [0x82, 6, 0, 1, 0, 1, b'a', 0];
assert_eq!(inspect(&wire, 64)?.frame_len, wire.len());
let (PacketRef::Subscribe(subscribe), _) = decode(&wire, 64)? else { unreachable!() };
assert_eq!(subscribe.filters.iter().next().unwrap().path, "a");
assert_eq!(subscribe.filters.iter().count(), 1); // restartable; another linear scan
# Ok::<(), mqttbytes_v4::Error>(())
```

`encode` is transactional. An empty or one-byte-short destination returns
`Error::InsufficientCapacity { required, available }` without changing it. With
`alloc`, conversion is an explicit allocation step:

```rust
# use mqttbytes_v4::{QoS, borrowed::{PacketRef, PublishRef}};
let view = PacketRef::Publish(PublishRef { dup: false, qos: QoS::AtMostOnce,
    retain: false, topic: "a", pkid: None, payload: b"data" });
let mut short = [0xa5; 2];
let before = short;
assert!(view.encode(&mut short).is_err());
assert_eq!(short, before);
# #[cfg(feature = "alloc")]
# {
let owned = mqttbytes_v4::borrowed::PacketRef::to_owned(view)?;
assert_eq!(owned.packet_type(), view.packet_type());
# }
# Ok::<(), mqttbytes_v4::Error>(())
```

The borrowed packet and all values read from it are tied to the lifetime of
the receive slice. Copy or convert the packet under `alloc` when it needs to
outlive that slice. The owned decoder retains `Bytes` ranges for binary fields
and the PUBLISH topic. `Packet::read` consumes a complete frame before decoding
its body, while header errors and incomplete frames leave the input untouched.
Low-level owned readers that accept a `FixedHeader` expect exactly that frame.
Pass a receive buffer containing several packets to `Packet::read` or
`borrowed::decode` instead.

In MQTT 3.1.1, the incoming size limit counts Remaining Length bytes. The
owned outgoing limit still counts the complete encoded packet.
The maximum MQTT Remaining Length is 268,435,455 bytes. A framed size limit is
checked after the fixed header arrives and before payload buffering.
`Error::InsufficientBytes` reports the minimum number of bytes needed to continue.

With `codec`, the owned compatibility model works with Tokio framing:

```rust,ignore
use bytes::BytesMut;
use mqttbytes_v4::v4::Codec;
use tokio_util::codec::Decoder;
let mut codec = Codec { max_incoming_size: 1024, max_outgoing_size: 1024 };
let packet = codec.decode(&mut BytesMut::from(&[0xc0, 0][..]))?;
```

This crate does not provide networking, an event loop, or broker session
management.
