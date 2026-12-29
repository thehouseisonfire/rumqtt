use mqttbytes_core::primitives::{Error, parse_fixed_header};

#[test]
fn primitive_errors_support_existing_exhaustive_matches() {
    let error = parse_fixed_header([0x30].iter()).unwrap_err();
    let required = match error {
        Error::InsufficientBytes(required) => required,
        Error::PayloadTooLong { .. }
        | Error::BoundaryCrossed(_)
        | Error::MalformedPacket
        | Error::MalformedRemainingLength
        | Error::TopicNotUtf8 { .. } => panic!("unexpected primitive error: {error}"),
    };
    assert_eq!(required, 1);
}
