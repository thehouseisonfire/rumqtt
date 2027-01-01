//! In-process comparison of the C ABI and the native borrowed MQTT 5 codec.
use mqttbytes::{
    MQTTBYTES_PUBLISH, MqttFields, MqttResult, mqttbytes_decode, mqttbytes_encode,
    mqttbytes_packet_free, mqttbytes_packet_get, mqttbytes_visit,
};
use mqttbytes_v5::borrowed::{self, PacketRef, PropertiesRef, PublishRef};
use std::{ffi::c_void, hint::black_box, ptr, time::Instant};

fn measure(label: &str, n: u32, mut f: impl FnMut()) {
    for _ in 0..1000 {
        f();
    }
    let mut samples = [0.0; 5];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..n {
            f();
        }
        *sample = start.elapsed().as_secs_f64() * 1e9 / f64::from(n);
    }
    samples.sort_by(f64::total_cmp);
    println!("{label:18} {:8.1} ns/op", samples[2]);
}

const unsafe extern "C" fn read_payload(fields: *const MqttFields, _: *mut c_void) {
    black_box(unsafe { (*fields).payload });
}

fn main() {
    for length in [32, 65536] {
        let payload = vec![0; length];
        let fields = MqttFields {
            version: 5,
            kind: MQTTBYTES_PUBLISH,
            topic: "sensor".into(),
            payload: payload.as_slice().into(),
            ..MqttFields::default()
        };
        let packet = PacketRef::Publish(PublishRef {
            dup: false,
            qos: mqttbytes_v5::QoS::AtMostOnce,
            retain: false,
            topic: "sensor",
            pkid: None,
            payload: &payload,
            properties: PropertiesRef::empty(),
        });
        let mut wire = vec![0; packet.encoded_len().unwrap()];
        let n = if length == 32 { 200_000 } else { 10_000 };
        println!("MQTT 5 PUBLISH, {length} payload bytes");
        measure("Rust encode", n, || {
            black_box(black_box(&packet).encode(black_box(&mut wire)).unwrap());
        });
        let encode: unsafe extern "C" fn(_, _, _) -> MqttResult = mqttbytes_encode;
        let visit: unsafe extern "C" fn(_, _, _, _, _) -> MqttResult = mqttbytes_visit;
        let decode: unsafe extern "C" fn(_, _, _, _) -> MqttResult = mqttbytes_decode;
        let (encode, visit, decode) = black_box((encode, visit, decode));
        measure("C ABI encode", n, || {
            assert_eq!(
                unsafe { encode(&raw const fields, wire.as_mut_ptr(), wire.len()) }.status,
                0
            );
        });
        let input = wire.as_slice().into();
        measure("Rust decode", n, || {
            let (PacketRef::Publish(p), _) = borrowed::decode(black_box(&wire), None).unwrap()
            else {
                unreachable!()
            };
            black_box(p.payload);
        });
        measure("C ABI visit", n, || {
            assert_eq!(
                unsafe { visit(5, input, 0, Some(read_payload), ptr::null_mut()) }.status,
                0
            );
        });
        measure("C ABI own/get/free", n, || {
            let mut handle = ptr::null_mut();
            let mut view = MqttFields::default();
            unsafe {
                assert_eq!(decode(5, input, 0, &raw mut handle).status, 0);
                assert_eq!(
                    mqttbytes_packet_get(handle, &raw mut view, ptr::null_mut()).status,
                    0
                );
                black_box(view.payload);
                mqttbytes_packet_free(handle);
            }
        });
    }
}
