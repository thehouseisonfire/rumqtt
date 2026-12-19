#![allow(
    clippy::mem_forget,
    reason = "SchemaRead derive from wincode emits mem::forget internally"
)]

use rumqttc::{Client, Event, Incoming, MqttOptions, PublishOptions, QoS};
use std::thread;
use std::time::{Duration, SystemTime};
use wincode::{SchemaRead, SchemaWrite};

#[derive(SchemaWrite, SchemaRead, Debug)]
struct Message {
    i: usize,
    time: SystemTime,
}

fn encode_message(value: &Message) -> Result<Vec<u8>, wincode::WriteError> {
    wincode::serialize(value)
}

impl TryFrom<&[u8]> for Message {
    type Error = wincode::ReadError;

    fn try_from(mut value: &[u8]) -> Result<Self, Self::Error> {
        let message = wincode::deserialize_from(&mut value)?;
        if !value.is_empty() {
            return Err(wincode::ReadError::InvalidValue(
                "trailing bytes after message",
            ));
        }
        Ok(message)
    }
}

fn main() {
    let mqtt_opts = MqttOptions::new("test-1", "localhost");

    let (client, mut connection) = Client::builder(mqtt_opts).capacity(10).build();
    client.subscribe("hello/rumqtt", QoS::AtMostOnce).unwrap();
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
