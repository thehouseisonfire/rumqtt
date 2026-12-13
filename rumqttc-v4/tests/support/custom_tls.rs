use crate::{CONNACK, Packet};
use rumqttc::{
    Broker, DynAsyncReadWrite, Event, EventLoop, MqttOptions, TlsConfiguration,
    TlsHandshakeConnector, Transport,
};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

const HOST: &str = "127.0.0.1";

// Script the caller-owned handshake so this test runs without a built-in TLS engine.
#[derive(Debug)]
struct TestConnector(u16);

impl TlsHandshakeConnector for TestConnector {
    fn connect(
        &self,
        server_name: String,
        port: u16,
        deadline: Option<Instant>,
        mut stream: DynAsyncReadWrite,
    ) -> Pin<Box<dyn Future<Output = io::Result<DynAsyncReadWrite>> + Send>> {
        assert_eq!(server_name, HOST);
        assert_eq!(port, self.0);
        assert!(deadline.is_some());

        Box::pin(async move {
            stream.write_u8(0xA5).await?;
            stream.flush().await?;
            if stream.read_u8().await? != 0x5A {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "handshake failed",
                ));
            }
            Ok(stream)
        })
    }
}

fn configuration(port: u16) -> TlsConfiguration {
    TlsConfiguration::Connector(Arc::new(TestConnector(port)))
}

async fn expect_connack(options: MqttOptions) {
    let mut eventloop = EventLoop::new(options, 1);
    assert!(matches!(
        eventloop.poll().await.unwrap(),
        Event::Incoming(Packet::ConnAck(_))
    ));
}

#[tokio::test]
async fn caller_supplied_tls_connector_runs_before_mqtt_connect() {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 0xA5);
        stream.write_u8(0x5A).await.unwrap();

        assert_eq!(stream.read_u8().await.unwrap(), 0x10);
        let remaining = stream.read_u8().await.unwrap();
        assert!(remaining < 128);
        stream
            .read_exact(&mut vec![0; usize::from(remaining)])
            .await
            .unwrap();
        stream.write_all(CONNACK).await.unwrap();
    });

    let mut options = MqttOptions::new("custom-tls", Broker::tcp(HOST, port));
    options.set_transport(Transport::tls_with_config(configuration(port)));
    expect_connack(options).await;
    server.await.unwrap();
}

#[tokio::test]
async fn failed_custom_tls_handshake_prevents_mqtt_connect() {
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 0xA5);
        stream.write_u8(0).await.unwrap();
        let mut byte = [0; 1];
        let received = timeout(Duration::from_secs(5), stream.read(&mut byte))
            .await
            .expect("client did not close the connection after the failed TLS handshake")
            .unwrap();
        assert_eq!(received, 0, "client sent data before TLS authentication");
    });

    let mut options = MqttOptions::new("custom-tls-failure", Broker::tcp(HOST, port));
    options.set_transport(Transport::tls_with_config(configuration(port)));
    let mut eventloop = EventLoop::new(options, 1);
    assert!(matches!(
        eventloop.poll().await,
        Err(rumqttc::ConnectionError::Tls(rumqttc::TlsError::Io(error)))
            if error.kind() == io::ErrorKind::InvalidData
    ));
    server.await.unwrap();
}

#[cfg(feature = "websocket")]
#[tokio::test]
#[allow(clippy::result_large_err)]
async fn caller_supplied_tls_connector_runs_before_websocket_upgrade() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
        },
    };

    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 0xA5);
        stream.write_u8(0x5A).await.unwrap();

        let mut websocket =
            accept_hdr_async(stream, |request: &Request, mut response: Response| {
                assert_eq!(request.uri(), "/mqtt");
                response
                    .headers_mut()
                    .insert("sec-websocket-protocol", "mqtt".parse().unwrap());
                Ok(response)
            })
            .await
            .unwrap();
        assert!(matches!(
            websocket.next().await.unwrap().unwrap(),
            Message::Binary(packet) if packet.first() == Some(&0x10)
        ));
        websocket
            .send(Message::Binary(CONNACK.to_vec().into()))
            .await
            .unwrap();
    });

    let options = MqttOptions::websocket_with_tls_config(
        "custom-wss",
        format!("wss://{HOST}:{port}/mqtt"),
        configuration(port),
    )
    .unwrap();
    expect_connack(options).await;
    server.await.unwrap();
}
