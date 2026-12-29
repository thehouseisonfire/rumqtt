use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;
thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|calls| calls.set(calls.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn borrowed_decode_inspect_iterate_size_and_encode_allocate_nothing() {
    use mqttbytes_v4::borrowed::{PacketRef, decode, inspect};
    let frame = [0x82, 0x06, 0x00, 0x01, 0x00, 0x01, b'a', 0x00];
    let mut output = [0u8; 16];

    ALLOCATIONS.set(0);
    assert_eq!(inspect(&frame, 16).unwrap().frame_len, frame.len());
    let (packet, remainder) = decode(&frame, 16).unwrap();
    assert_eq!(remainder, []);
    let PacketRef::Subscribe(subscribe) = packet else {
        panic!("expected subscribe")
    };
    assert_eq!(subscribe.filters.iter().count(), 1);
    assert_eq!(subscribe.filters.iter().count(), 1);
    let size = packet.encoded_len().unwrap();
    assert_eq!(packet.encode(&mut output).unwrap(), size);
    assert_eq!(ALLOCATIONS.get(), 0);
}

#[cfg(feature = "alloc")]
#[test]
fn typed_reader_rejects_an_unexpected_suback_before_allocating_reasons() {
    use bytes::BytesMut;
    use mqttbytes_v4::{Error, check, v4::ConnAck};

    // SUBACK with 4096 successful reasons. An invalid last reason must
    // receive the same type error without visiting the list either.
    for last in [0, 0xff] {
        let mut frame = BytesMut::from(&[0x90, 0x82, 0x20, 0x12, 0x34][..]);
        frame.resize(frame.len() + 4096, 0);
        *frame.last_mut().unwrap() = last;
        let frame = frame.freeze();
        let header = check(frame.iter(), usize::MAX).unwrap();

        ALLOCATIONS.set(Default::default());
        let result = ConnAck::read(header, frame);
        let calls = ALLOCATIONS.get();
        assert!(matches!(result, Err(Error::IncorrectPacketFormat)));
        assert_eq!(calls, 0);
    }
}
