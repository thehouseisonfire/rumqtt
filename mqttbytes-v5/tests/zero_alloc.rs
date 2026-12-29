use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;

#[derive(Clone, Copy, Default)]
struct Allocations {
    calls: usize,
    largest: usize,
}

thread_local! {
    static ALLOCATIONS: Cell<Allocations> = const { Cell::new(Allocations { calls: 0, largest: 0 }) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|counter| {
            let mut stats = counter.get();
            stats.calls += 1;
            stats.largest = stats.largest.max(layout.size());
            counter.set(stats);
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn compact_disconnect_uses_no_allocator() {
    use mqttbytes_v5::borrowed::{DisconnectRef, PropertiesRef};
    let packet = DisconnectRef {
        reason: 0x82,
        properties: PropertiesRef::empty(),
    };
    let mut out = [0; 3];
    ALLOCATIONS.set(Allocations::default());
    assert_eq!(packet.compact_encoded_len().unwrap(), 3);
    assert_eq!(packet.encode_compact(&mut out).unwrap(), 3);
    assert_eq!(out, [0xe0, 1, 0x82]);
    assert_eq!(ALLOCATIONS.get().calls, 0);
}

#[test]
fn borrowed_decode_inspect_iterate_size_and_encode_allocate_nothing() {
    use mqttbytes_v5::borrowed::{PacketRef, decode, inspect};
    let frame = [
        0x30, 0x0D, 0x00, 0x01, b'a', 0x07, 0x26, 0x00, 0x01, b'k', 0x00, 0x01, b'v', b'x', b'y',
    ];
    let mut output = [0u8; 32];
    ALLOCATIONS.set(Allocations::default());
    assert_eq!(inspect(&frame, None).unwrap().frame_len, frame.len());
    let (packet, remainder) = decode(&frame, None).unwrap();
    assert_eq!(remainder, []);
    let PacketRef::Publish(publish) = packet else {
        panic!("expected publish")
    };
    assert_eq!(publish.properties.iter().count(), 1);
    assert_eq!(publish.properties.iter().count(), 1);
    let size = packet.encoded_len().unwrap();
    assert_eq!(packet.encode(&mut output).unwrap(), size);
    assert_eq!(ALLOCATIONS.get().calls, 0);
}

#[cfg(feature = "alloc")]
#[test]
fn malformed_publish_topics_and_connack_flags_do_not_allocate_properties() {
    use bytes::BytesMut;
    use mqttbytes_core::cursor::write_fixed_header;
    use mqttbytes_v5::{
        Error,
        v5::{Packet, PublishProperties},
    };

    let mut properties = BytesMut::new();
    PublishProperties {
        user_properties: vec![("k".into(), "v".repeat(4096)); 32],
        ..PublishProperties::default()
    }
    .write(&mut properties)
    .unwrap();

    for (first, prefix, expected) in [
        (0x30, b"\0\x01#".as_slice(), Error::MalformedPacket),
        (0x30, b"\0\x01+".as_slice(), Error::MalformedPacket),
        (0x30, b"\0\x01\0".as_slice(), Error::MalformedPacket),
        (0x20, b"\x02\0".as_slice(), Error::IncorrectPacketFormat),
        (0x20, b"\x01\x80".as_slice(), Error::ProtocolError),
    ] {
        let read = |section: &[u8]| {
            let mut frame = BytesMut::new();
            write_fixed_header(&mut frame, first, prefix.len() + section.len()).unwrap();
            frame.extend_from_slice(prefix);
            frame.extend_from_slice(section);

            ALLOCATIONS.set(Allocations::default());
            let result = Packet::read(&mut frame, None);
            let allocations = ALLOCATIONS.get();
            assert_eq!(
                core::mem::discriminant(&result.unwrap_err()),
                core::mem::discriminant(&expected)
            );
            allocations
        };
        let empty = read(b"\0");
        let populated = read(&properties);
        assert_eq!(populated.calls, empty.calls);
        assert_eq!(populated.largest, empty.largest);
    }
}

#[cfg(feature = "alloc")]
#[test]
fn malformed_ack_does_not_reserve_space_for_the_whole_reason_list() {
    use bytes::BytesMut;
    use mqttbytes_v5::{Error, v5::Packet};

    const REASONS: usize = 1 << 20;
    const REASON_START: usize = 7;
    for first in [0x90, 0xb0] {
        for bad_index in [0, 1, 33] {
            // Remaining Length is the reason list plus the packet identifier
            // and an empty property section.
            let mut frame = BytesMut::from(&[first, 0x83, 0x80, 0x40, 0, 1, 0][..]);
            frame.resize(REASON_START + REASONS, 0);
            frame[REASON_START + bad_index] = 0xff;

            ALLOCATIONS.set(Allocations::default());
            let result = Packet::read(&mut frame, None);
            let allocations = ALLOCATIONS.get();
            assert!(matches!(
                result,
                Err(Error::InvalidSubscribeReasonCode(0xff))
            ));
            if bad_index == 0 {
                assert_eq!(allocations.calls, 0);
            }
            assert!(allocations.largest <= 128);
        }
    }
}

#[cfg(feature = "alloc")]
#[test]
fn typed_reader_rejects_an_unexpected_suback_before_allocating_reasons() {
    use bytes::BytesMut;
    use mqttbytes_v5::{Error, check, v5::ConnAck};

    // SUBACK with 4096 successful reasons. An invalid last reason must
    // receive the same type error without visiting the list either.
    for last in [0, 0xff] {
        let mut frame = BytesMut::from(&[0x90, 0x83, 0x20, 0x12, 0x34, 0][..]);
        frame.resize(frame.len() + 4096, 0);
        *frame.last_mut().unwrap() = last;
        let frame = frame.freeze();
        let header = check(frame.iter(), None).unwrap();

        ALLOCATIONS.set(Default::default());
        let result = ConnAck::read(header, frame);
        let calls = ALLOCATIONS.get().calls;
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
        assert_eq!(calls, 0);
    }
}
