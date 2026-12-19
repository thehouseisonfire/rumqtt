//! Example of how to configure rumqttc to connect to a server using TLS and authentication.
use std::error::Error;

use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, TlsConfiguration, Transport};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    pretty_env_logger::init();
    color_backtrace::install();

    let mut mqttoptions = MqttOptions::new("test-1", ("mqtt.example.server", 8883));
    mqttoptions.set_keep_alive(5);
    mqttoptions.set_credentials("username", "password");

    mqttoptions.set_transport(Transport::tls_with_config(
        TlsConfiguration::try_default_rustls()?,
    ));

    let (_client, mut eventloop) = AsyncClient::builder(mqttoptions).capacity(10).build();

    loop {
        match eventloop.poll().await {
            Ok(Event::Incoming(Incoming::Publish(p))) => {
                println!(
                    "Topic: {}, Payload: {:?}",
                    String::from_utf8_lossy(&p.topic),
                    p.payload
                );
            }
            Ok(Event::Incoming(i)) => {
                println!("Incoming = {i:?}");
            }
            Ok(Event::Outgoing(o)) => println!("Outgoing = {o:?}"),
            Err(e) => {
                println!("Error = {e:?}");
                return Ok(());
            }
        }
    }
}
