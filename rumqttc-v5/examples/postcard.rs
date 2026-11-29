use bytes::{Bytes, BytesMut};
use rumqttc::mqttbytes::QoS;
use rumqttc::{Client, Event, Incoming, MqttOptions, PublishOptions, SubscribeReasonCode};
use serde::{Deserialize, Serialize};
use std::thread;
use std::time::{Duration, SystemTime};

#[derive(Serialize, Deserialize, Debug)]
struct Message {
    i: usize,
    time: SystemTime,
}

fn encode_message(value: &Message) -> postcard::Result<Bytes> {
    // Reserve enough for the index, epoch seconds, and nanoseconds (10 + 10 + 5 bytes).
    let payload = postcard::to_extend(value, BytesMut::with_capacity(25))?;
    Ok(payload.freeze())
}

impl TryFrom<&[u8]> for Message {
    type Error = postcard::Error;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        postcard::from_bytes(value)
    }
}

fn main() {
    let mqtt_opts = MqttOptions::new("test-1", ("localhost", 1884));

    let (client, mut connection) = Client::builder(mqtt_opts).capacity(10).build();
    client.subscribe("hello/rumqtt", QoS::AtMostOnce).unwrap();

    // Wait for the subscription to become active before publishing to it.
    let suback = connection
        .iter()
        .flatten()
        .find_map(|event| match event {
            Event::Incoming(Incoming::SubAck(ack)) => Some(ack),
            _ => None,
        })
        .expect("connection closed before SUBACK");
    assert_eq!(
        suback.return_codes,
        [SubscribeReasonCode::Success(QoS::AtMostOnce)]
    );

    thread::spawn(move || {
        for i in 0..10 {
            let message = Message {
                i,
                time: SystemTime::now(),
            };

            client
                .publish(
                    "hello/rumqtt",
                    encode_message(&message).unwrap(),
                    PublishOptions::new(QoS::AtLeastOnce),
                )
                .unwrap();
            thread::sleep(Duration::from_millis(100));
        }
    });

    // Iterate to poll the eventloop for connection progress
    for notification in connection.iter().flatten() {
        if let Event::Incoming(Incoming::Publish(packet)) = notification {
            match Message::try_from(packet.payload.as_ref()) {
                Ok(message) => println!("Payload = {message:?}"),
                Err(error) => println!("Error = {error}"),
            }
        }
    }
}
