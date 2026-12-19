use rumqttc::PublishOptions;
use rumqttc::mqttbytes::v5::AuthProperties;
use rumqttc::{AsyncClient, MqttOptions, mqttbytes::QoS};
use rumqttc::{TlsConfiguration, Transport};
use std::error::Error;
use tokio::task;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let pubsub_access_token = "";

    let mut mqttoptions = MqttOptions::new("client1-session1", ("MQTT hostname", 8883));
    mqttoptions.set_authentication_method(Some("OAUTH2-JWT".to_string()));
    mqttoptions.set_authentication_data(Some(pubsub_access_token.into()));

    mqttoptions.set_transport(Transport::tls_with_config(
        TlsConfiguration::try_default_rustls()?,
    ));

    let (client, mut eventloop) = AsyncClient::builder(mqttoptions).capacity(10).build();

    task::spawn(async move {
        client.subscribe("topic1", QoS::AtLeastOnce).await.unwrap();
        client
            .publish(
                "topic1",
                "hello world",
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .await
            .unwrap();

        // Re-authentication test.
        let props = AuthProperties {
            method: Some("OAUTH2-JWT".to_string()),
            data: Some(pubsub_access_token.into()),
            reason: None,
            user_properties: Vec::new(),
        };

        client.reauth(Some(props)).await.unwrap();
    });

    loop {
        let notification = eventloop.poll().await;

        match notification {
            Ok(event) => println!("{event:?}"),
            Err(e) => {
                println!("Error = {e:?}");
                break;
            }
        }
    }

    Ok(())
}
