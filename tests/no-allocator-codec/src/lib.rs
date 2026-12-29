#![no_std]

pub fn exercise_allocator_free_codecs() -> usize {
    use mqttbytes_v4::{QoS, borrowed as v4};
    let filters = [v4::SubscribeFilterRef {
        path: "a/+",
        qos: QoS::AtLeastOnce,
    }];
    let reasons = [v4::SubscribeReasonCodeRef::Success(QoS::AtLeastOnce)];
    let topics = ["a/#"];
    let ids = v4::PacketIdRef { pkid: 1 };
    let packets = [
        v4::PacketRef::Connect(v4::ConnectRef {
            keep_alive: 30,
            client_id: "embedded",
            clean_session: true,
            last_will: None,
            auth: v4::ConnectAuthRef::None,
        }),
        v4::PacketRef::ConnAck(v4::ConnAckRef {
            session_present: false,
            code: v4::ConnectReturnCodeRef::Success,
        }),
        v4::PacketRef::Publish(v4::PublishRef {
            dup: false,
            qos: QoS::AtMostOnce,
            retain: false,
            topic: "a/b",
            pkid: None,
            payload: b"data",
        }),
        v4::PacketRef::PubAck(ids),
        v4::PacketRef::PubRec(ids),
        v4::PacketRef::PubRel(ids),
        v4::PacketRef::PubComp(ids),
        v4::PacketRef::Subscribe(v4::SubscribeRef {
            pkid: 1,
            filters: v4::SubscribeFiltersRef::from_slice(&filters),
        }),
        v4::PacketRef::SubAck(v4::SubAckRef {
            pkid: 1,
            return_codes: v4::SubscribeReasonsRef::from_slice(&reasons),
        }),
        v4::PacketRef::Unsubscribe(v4::UnsubscribeRef {
            pkid: 1,
            topics: v4::TopicFiltersRef::from_slice(&topics),
        }),
        v4::PacketRef::UnsubAck(ids),
        v4::PacketRef::PingReq,
        v4::PacketRef::PingResp,
        v4::PacketRef::Disconnect,
    ];
    let mut output = [0u8; 256];
    let mut total = 0;
    for packet in packets {
        if let Ok(written) = packet.encode(&mut output) {
            if let Ok(info) = v4::inspect(&output[..written], 256) {
                total += info.frame_len;
            }
            if let Ok((decoded, remainder)) = v4::decode(&output[..written], 256) {
                total += remainder.len() + decoded.encoded_len().unwrap_or(0);
                match decoded {
                    v4::PacketRef::Connect(value) => total += value.client_id.len(),
                    v4::PacketRef::ConnAck(value) => total += usize::from(value.session_present),
                    v4::PacketRef::Publish(value) => {
                        total += value.topic.len() + value.payload.len()
                    }
                    v4::PacketRef::PubAck(value)
                    | v4::PacketRef::PubRec(value)
                    | v4::PacketRef::PubRel(value)
                    | v4::PacketRef::PubComp(value)
                    | v4::PacketRef::UnsubAck(value) => total += usize::from(value.pkid),
                    v4::PacketRef::Subscribe(value) => {
                        total += value.filters.iter().count() + value.filters.iter().count();
                    }
                    v4::PacketRef::SubAck(value) => {
                        total +=
                            value.return_codes.iter().count() + value.return_codes.iter().count();
                    }
                    v4::PacketRef::Unsubscribe(value) => {
                        total += value.topics.iter().count() + value.topics.iter().count();
                    }
                    v4::PacketRef::PingReq
                    | v4::PacketRef::PingResp
                    | v4::PacketRef::Disconnect => {}
                }
            }
        }
    }

    use mqttbytes_v5::borrowed as v5;
    let disconnect = v5::DisconnectRef {
        reason: 0x82,
        properties: v5::PropertiesRef::empty(),
    };
    total += disconnect.compact_encoded_len().unwrap_or(0);
    total += disconnect.encode_compact(&mut output[..3]).unwrap_or(0);
    let props = [v5::PropertyRef::UserProperty("k", "v")];
    let properties = v5::PropertiesRef::from_slice(&props);
    let filters = [v5::SubscribeFilterRef {
        path: "a/+",
        qos: mqttbytes_v5::QoS::AtLeastOnce,
        nolocal: false,
        preserve_retain: false,
        retain_forward_rule: 0,
    }];
    let topics = ["a/#"];
    let sub_reasons = [0u8];
    let unsub_reasons = [0u8];
    let ack = v5::AckRef {
        pkid: 1,
        reason: 0,
        properties: v5::PropertiesRef::empty(),
    };
    let packets = [
        v5::PacketRef::Connect(v5::ConnectRef {
            keep_alive: 30,
            client_id: "embedded",
            clean_start: true,
            properties,
            last_will: None,
            auth: v5::ConnectAuthRef::None,
        }),
        v5::PacketRef::ConnAck(v5::ConnAckRef {
            session_present: false,
            reason: 0,
            properties,
        }),
        v5::PacketRef::Publish(v5::PublishRef {
            dup: false,
            qos: mqttbytes_v5::QoS::AtMostOnce,
            retain: false,
            topic: "a/b",
            pkid: None,
            payload: b"data",
            properties,
        }),
        v5::PacketRef::PubAck(ack),
        v5::PacketRef::PubRec(ack),
        v5::PacketRef::PubRel(ack),
        v5::PacketRef::PubComp(ack),
        v5::PacketRef::Subscribe(v5::SubscribeRef {
            pkid: 1,
            filters: v5::SubscribeFiltersRef::from_slice(&filters),
            properties,
        }),
        v5::PacketRef::SubAck(v5::ReasonAckRef {
            pkid: 1,
            reasons: v5::ReasonCodesRef::from_slice(&sub_reasons),
            properties,
        }),
        v5::PacketRef::Unsubscribe(v5::UnsubscribeRef {
            pkid: 1,
            filters: v5::TopicFiltersRef::from_slice(&topics),
            properties,
        }),
        v5::PacketRef::UnsubAck(v5::ReasonAckRef {
            pkid: 1,
            reasons: v5::ReasonCodesRef::from_slice(&unsub_reasons),
            properties,
        }),
        v5::PacketRef::PingReq,
        v5::PacketRef::PingResp,
        v5::PacketRef::Disconnect(v5::DisconnectRef {
            reason: 0,
            properties: v5::PropertiesRef::empty(),
        }),
        v5::PacketRef::Auth(v5::AuthRef {
            reason: 0,
            properties: v5::PropertiesRef::empty(),
        }),
    ];
    for packet in packets {
        if let Ok(written) = packet.encode(&mut output) {
            if let Ok(info) = v5::inspect(&output[..written], None) {
                total += info.frame_len;
            }
            if let Ok((decoded, remainder)) = v5::decode(&output[..written], None) {
                total += remainder.len() + decoded.encoded_len().unwrap_or(0);
                match decoded {
                    v5::PacketRef::Connect(value) => {
                        total += value.client_id.len() + value.properties.iter().count();
                    }
                    v5::PacketRef::ConnAck(value) => total += value.properties.iter().count(),
                    v5::PacketRef::Publish(value) => {
                        total += value.topic.len()
                            + value.payload.len()
                            + value.properties.iter().count();
                    }
                    v5::PacketRef::PubAck(value)
                    | v5::PacketRef::PubRec(value)
                    | v5::PacketRef::PubRel(value)
                    | v5::PacketRef::PubComp(value) => total += value.properties.iter().count(),
                    v5::PacketRef::Subscribe(value) => {
                        total += value.properties.iter().count();
                        total += value.filters.iter().count() + value.filters.iter().count();
                    }
                    v5::PacketRef::SubAck(value) | v5::PacketRef::UnsubAck(value) => {
                        total += value.properties.iter().count();
                        total += value.reasons.iter().count() + value.reasons.iter().count();
                    }
                    v5::PacketRef::Unsubscribe(value) => {
                        total += value.properties.iter().count();
                        total += value.filters.iter().count() + value.filters.iter().count();
                    }
                    v5::PacketRef::Disconnect(value) => total += value.properties.iter().count(),
                    v5::PacketRef::Auth(value) => total += value.properties.iter().count(),
                    v5::PacketRef::PingReq | v5::PacketRef::PingResp => {}
                }
            }
        }
    }
    total
}
