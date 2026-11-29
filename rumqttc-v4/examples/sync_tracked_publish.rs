use std::{error::Error, thread};

use rumqttc::{Client, ConnectionError, Event, MqttOptions, Outgoing, PublishOptions};

fn main() -> Result<(), Box<dyn Error>> {
    let (client, mut connection) =
        Client::builder(MqttOptions::new("sync-tracked-v4", "localhost"))
            .capacity(10)
            .build();

    let driver = thread::spawn(move || {
        for event in connection.iter() {
            if matches!(event?, Event::Outgoing(Outgoing::Disconnect)) {
                break;
            }
        }
        Ok::<(), ConnectionError>(())
    });

    let result = (|| {
        for payload in ["first", "second"] {
            let notice = client.publish_tracked(
                "events/ordered",
                payload,
                PublishOptions::at_least_once(),
            )?;
            notice.wait_completion()?;
            println!("Broker acknowledged {payload}");
        }
        client.disconnect()?;
        Ok(())
    })();

    drop(client);
    driver.join().expect("connection thread panicked")?;
    result
}
