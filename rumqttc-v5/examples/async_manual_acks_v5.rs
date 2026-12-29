use rumqttc::PublishOptions;
use rumqttc::mqttbytes::QoS;
use rumqttc::mqttbytes::v5::{
    Packet, PubAckProperties, PubAckReason, PubRecProperties, PubRecReason,
};
use tokio::{task, time};

use rumqttc::{AckMode, AsyncClient, Event, EventLoop, ManualAck, MqttOptions};
use std::error::Error;
use std::time::Duration;

fn create_conn() -> (AsyncClient, EventLoop) {
    let mut mqttoptions = MqttOptions::new("test-1", ("localhost", 1884));
    mqttoptions
        .set_keep_alive(5)
        .set_session_expiry_interval(u32::MAX.into())
        .set_ack_mode(AckMode::Manual)
        .set_clean_start(false);

    AsyncClient::builder(mqttoptions).capacity(10).build()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    // Spawn work that uses cloned clients so the event loop can keep polling.
    pretty_env_logger::init();

    // create mqtt connection with clean_session = false and AckMode::Manual
    let (client, mut eventloop) = create_conn();

    // subscribe example topic
    client
        .subscribe("hello/world", QoS::AtLeastOnce)
        .await
        .unwrap();

    task::spawn(async move {
        // send some messages to example topic and disconnect
        requests(&client).await;
        client.disconnect().await.unwrap();
    });

    // get subscribed messages without acking
    loop {
        let event = eventloop.poll().await;
        match &event {
            Ok(v) => {
                println!("Event = {v:?}");
            }
            Err(e) => {
                println!("Error = {e:?}");
                break;
            }
        }
    }

    // create new broker connection
    let (client, mut eventloop) = create_conn();

    while let Ok(event) = eventloop.poll().await {
        println!("{event:?}");

        if let Event::Incoming(packet) = event {
            let Packet::Publish(publish) = packet else {
                continue;
            };
            let Some(mut ack) = client.prepare_delivery_ack(&publish) else {
                continue;
            };
            let add_properties = (publish.pkid & 1) != 0;
            // Keep polling while the acknowledgement waits for channel capacity.
            let c = client.clone();
            tokio::spawn(async move {
                if add_properties {
                    customize_ack(ack.packet_mut());
                }

                c.ack_delivery(ack).await.unwrap();
            });
        }
    }

    Ok(())
}

fn customize_ack(ack: &mut ManualAck) {
    match ack {
        ManualAck::PubAck(puback) => {
            puback.reason = PubAckReason::Success;
            puback.properties = Some(PubAckProperties {
                reason_string: Some("Publication accepted".to_owned()),
                user_properties: vec![("source".to_owned(), "example".to_owned())],
            });
        }
        ManualAck::PubRec(pubrec) => {
            pubrec.reason = PubRecReason::Success;
            pubrec.properties = Some(PubRecProperties {
                reason_string: Some("Accepted for QoS2 handshake".to_owned()),
                user_properties: vec![("source".to_owned(), "example".to_owned())],
            });
        }
    }
}

async fn requests(client: &AsyncClient) {
    for i in 1..=10 {
        client
            .publish(
                "hello/world",
                vec![1; i],
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();

        time::sleep(Duration::from_secs(1)).await;
    }
}

#[test]
fn customized_client_acknowledgements_use_success() {
    use rumqttc::{PubAck, PubRec};

    for mut ack in [
        ManualAck::PubAck(PubAck::new(1, None)),
        ManualAck::PubRec(PubRec::new(1, None)),
    ] {
        customize_ack(&mut ack);
        match ack {
            ManualAck::PubAck(packet) => {
                assert!(packet.properties.is_some());
                assert_eq!(packet.reason, PubAckReason::Success);
            }
            ManualAck::PubRec(packet) => {
                assert!(packet.properties.is_some());
                assert_eq!(packet.reason, PubRecReason::Success);
            }
        }
    }
}
