#![cfg(feature = "custom-tls")]

use rumqttc::mqttbytes::v5::Packet;

const CONNACK: &[u8] = &[0x20, 3, 0, 0, 0];

#[path = "support/custom_tls.rs"]
mod custom_tls;
