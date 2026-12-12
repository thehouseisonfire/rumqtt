#![cfg(feature = "websocket")]

#[path = "support/websocket_request_context.rs"]
mod request_context;

use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
#[cfg(feature = "use-native-tls")]
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
#[cfg(feature = "socks-proxy")]
use rumqttc::Proxy;
use rumqttc::PublishOptions;
#[cfg(feature = "use-native-tls")]
use rumqttc::TlsConfiguration;
#[cfg(any(
    feature = "use-native-tls",
    all(
        feature = "use-rustls-no-provider",
        any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
    )
))]
use rumqttc::Transport;
use rumqttc::mqttbytes::v4::{ConnAck, ConnectReturnCode, Packet};
use rumqttc::{AsyncClient, Broker, MqttOptions, QoS};
#[cfg(all(
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
use std::sync::Once;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
#[cfg(feature = "use-native-tls")]
use std::time::SystemTime;
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(feature = "socks-proxy")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
#[cfg(feature = "socks-proxy")]
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
#[cfg(feature = "use-native-tls")]
use tokio_native_tls::{
    TlsAcceptor as NativeTlsAcceptor,
    native_tls::{self, Identity},
};
#[cfg(all(
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
use tokio_rustls::{
    TlsAcceptor as RustlsTlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
    },
};

const MAX_PACKET_SIZE: usize = 1024 * 1024;
const TOTAL_MESSAGES: usize = 100;
const FIRST_CONNECTION_MESSAGES: usize = 20;

#[cfg(all(feature = "use-rustls-no-provider", feature = "use-rustls-ring"))]
fn install_test_rustls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[allow(
            deprecated,
            reason = "Exercise the explicitly selected Ring TLS backend"
        )]
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(all(
    feature = "use-rustls-no-provider",
    not(feature = "use-rustls-ring"),
    feature = "use-rustls-aws-lc"
))]
fn install_test_rustls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        drop(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default());
    });
}

fn encode_packet(packet: Packet) -> Vec<u8> {
    let mut buffer = BytesMut::with_capacity(128);
    packet.write(&mut buffer, MAX_PACKET_SIZE).unwrap();
    buffer.to_vec()
}

#[expect(clippy::result_large_err, reason = "tungstenite callback API")]
fn websocket_handshake_callback(
    request: &Request,
    mut response: Response,
) -> Result<Response, ErrorResponse> {
    let protocol = request
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(protocol.contains("mqtt"));

    response
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
    Ok(response)
}

async fn send_packet(
    ws: &mut tokio_tungstenite::WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    packet: Packet,
) {
    ws.send(Message::Binary(encode_packet(packet).into()))
        .await
        .unwrap();
}

async fn process_websocket_connection(
    websocket: &mut tokio_tungstenite::WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    publish_counter: &AtomicUsize,
    close_after_publish_count: Option<usize>,
) {
    while let Some(frame) = websocket.next().await {
        let message = match frame {
            Ok(message) => message,
            Err(_) => break,
        };

        match message {
            Message::Binary(data) => {
                let mut bytes = BytesMut::from(data.as_ref());
                while !bytes.is_empty() {
                    match Packet::read(&mut bytes, MAX_PACKET_SIZE).unwrap() {
                        Packet::Connect(_) => {
                            send_packet(
                                websocket,
                                Packet::ConnAck(ConnAck::new(ConnectReturnCode::Success, false)),
                            )
                            .await;
                        }
                        Packet::Publish(_) => {
                            let current = publish_counter.fetch_add(1, Ordering::SeqCst) + 1;
                            if close_after_publish_count == Some(current) {
                                websocket.close(None).await.unwrap();
                                return;
                            }
                        }
                        Packet::PingReq => {
                            send_packet(websocket, Packet::PingResp).await;
                        }
                        Packet::Disconnect => return,
                        _ => {}
                    }
                }
            }
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Text(_) => {}
            Message::Frame(_) => {}
        }
    }
}

async fn publish_with_retry(client: &AsyncClient, payload: [u8; 2]) {
    loop {
        let publish_result = client
            .publish(
                "ws/migration",
                payload.to_vec(),
                PublishOptions::new(QoS::AtMostOnce),
            )
            .await;

        if publish_result.is_ok() {
            break;
        }

        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_at_least(counter: &AtomicUsize, value: usize, timeout_duration: Duration) {
    timeout(timeout_duration, async {
        while counter.load(Ordering::SeqCst) < value {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(feature = "socks-proxy")]
async fn spawn_socks5_relay() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut downstream, _) = listener.accept().await.unwrap();

        assert_eq!(downstream.read_u8().await.unwrap(), 5);
        let method_count = downstream.read_u8().await.unwrap() as usize;
        let mut methods = vec![0; method_count];
        downstream.read_exact(&mut methods).await.unwrap();
        assert_eq!(methods, [0]);
        downstream.write_all(&[5, 0]).await.unwrap();

        assert_eq!(downstream.read_u8().await.unwrap(), 5);
        assert_eq!(downstream.read_u8().await.unwrap(), 1);
        assert_eq!(downstream.read_u8().await.unwrap(), 0);
        let address_type = downstream.read_u8().await.unwrap();
        let host = match address_type {
            1 => {
                let mut octets = [0; 4];
                downstream.read_exact(&mut octets).await.unwrap();
                std::net::Ipv4Addr::from(octets).to_string()
            }
            3 => {
                let length = downstream.read_u8().await.unwrap() as usize;
                let mut domain = vec![0; length];
                downstream.read_exact(&mut domain).await.unwrap();
                String::from_utf8(domain).unwrap()
            }
            other => panic!("unexpected SOCKS5 address type {other}"),
        };
        let target_port = downstream.read_u16().await.unwrap();
        let mut upstream = TcpStream::connect((host.as_str(), target_port))
            .await
            .unwrap();
        downstream
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream)
            .await
            .unwrap();
    });
    (port, task)
}

#[tokio::test]
async fn websocket_client_reconnects_and_delivers_all_messages() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let connection_count = Arc::new(AtomicUsize::new(0));
    let received_count = Arc::new(AtomicUsize::new(0));

    let server_connection_count = Arc::clone(&connection_count);
    let server_received_count = Arc::clone(&received_count);

    let server_task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let this_connection = server_connection_count.fetch_add(1, Ordering::SeqCst) + 1;

            let mut websocket = accept_hdr_async(stream, websocket_handshake_callback)
                .await
                .unwrap();
            let close_after_publish_count =
                (this_connection == 1).then_some(FIRST_CONNECTION_MESSAGES);
            process_websocket_connection(
                &mut websocket,
                &server_received_count,
                close_after_publish_count,
            )
            .await;

            if server_received_count.load(Ordering::SeqCst) >= TOTAL_MESSAGES {
                break;
            }
        }
    });

    let mut mqtt_options = MqttOptions::new(
        "ws-adapter-test",
        Broker::websocket(format!("ws://127.0.0.1:{port}/mqtt")).expect("valid websocket broker"),
    );
    mqtt_options.set_keep_alive(2);

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(100).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });

    for index in 0..FIRST_CONNECTION_MESSAGES {
        publish_with_retry(&client, [0xAB, index as u8]).await;
    }

    wait_for_at_least(
        &received_count,
        FIRST_CONNECTION_MESSAGES,
        Duration::from_secs(10),
    )
    .await;

    wait_for_at_least(&connection_count, 2, Duration::from_secs(10)).await;

    for index in FIRST_CONNECTION_MESSAGES..TOTAL_MESSAGES {
        publish_with_retry(&client, [0xAB, index as u8]).await;
    }

    wait_for_at_least(&received_count, TOTAL_MESSAGES, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );

    server_task.await.unwrap();

    assert_eq!(received_count.load(Ordering::SeqCst), TOTAL_MESSAGES);
    assert!(connection_count.load(Ordering::SeqCst) >= 2);
}

#[cfg(all(
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
fn make_rustls_wss_acceptor_and_ca() -> (RustlsTlsAcceptor, Vec<u8>) {
    install_test_rustls_provider();

    let certified_key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_pem = certified_key.cert.pem();
    let key_pem = certified_key.signing_key.serialize_pem();

    let cert_chain = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let private_key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();

    let provider = rumqttc_core::rustls_crypto_provider().unwrap();
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert_chain, private_key)
        .unwrap();

    (
        RustlsTlsAcceptor::from(Arc::new(server_config)),
        cert_pem.into_bytes(),
    )
}

#[cfg(feature = "use-native-tls")]
fn make_native_wss_acceptor_and_ca() -> (NativeTlsAcceptor, Vec<u8>) {
    let key_pem = include_bytes!("../../tests/fixtures/native_tls_localhost_key_pkcs8.pem");
    let now = SystemTime::now();
    let not_before = (now - Duration::from_secs(24 * 60 * 60)).into();
    let not_after = (now + Duration::from_secs(365 * 24 * 60 * 60)).into();

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "rumqtt test CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.not_before = not_before;
    ca_params.not_after = not_after;
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

    let leaf_key = KeyPair::from_pem(std::str::from_utf8(key_pem).unwrap()).unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.not_before = not_before;
    leaf_params.not_after = not_after;
    let cert_pem = leaf_params.signed_by(&leaf_key, &ca).unwrap().pem();

    let identity = Identity::from_pkcs8(cert_pem.as_bytes(), key_pem).unwrap();
    let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();

    (NativeTlsAcceptor::from(acceptor), ca.pem().into_bytes())
}

#[cfg(all(
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
#[tokio::test]
async fn wss_client_publishes_over_tls_websocket() {
    let (tls_acceptor, cert_pem) = make_rustls_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let publish_count = Arc::new(AtomicUsize::new(0));
    let server_publish_count = Arc::clone(&publish_count);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls_stream = tls_acceptor.accept(stream).await.unwrap();

        let mut websocket = accept_hdr_async(tls_stream, websocket_handshake_callback)
            .await
            .unwrap();
        process_websocket_connection(&mut websocket, &server_publish_count, None).await;
    });

    let mut mqtt_options = MqttOptions::new(
        "wss-adapter-test",
        Broker::websocket(format!("ws://localhost:{port}/mqtt")).expect("valid websocket broker"),
    );
    mqtt_options.set_transport(Transport::wss(cert_pem, None, None));
    mqtt_options.set_keep_alive(2);

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(20).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });

    for index in 0..10 {
        publish_with_retry(&client, [0xCD, index]).await;
    }

    wait_for_at_least(&publish_count, 10, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );
    server_task.await.unwrap();

    assert_eq!(publish_count.load(Ordering::SeqCst), 10);
}

#[cfg(all(
    feature = "socks-proxy",
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
#[tokio::test]
async fn wss_client_publishes_through_socks5() {
    let (tls_acceptor, cert_pem) = make_rustls_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker_port = listener.local_addr().unwrap().port();
    let (proxy_port, proxy_task) = spawn_socks5_relay().await;

    let publish_count = Arc::new(AtomicUsize::new(0));
    let server_publish_count = Arc::clone(&publish_count);
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls_stream = tls_acceptor.accept(stream).await.unwrap();
        let mut websocket = accept_hdr_async(tls_stream, websocket_handshake_callback)
            .await
            .unwrap();
        process_websocket_connection(&mut websocket, &server_publish_count, None).await;
    });

    let mut mqtt_options = MqttOptions::new(
        "wss-socks5-test",
        Broker::websocket(format!("ws://localhost:{broker_port}/mqtt"))
            .expect("valid websocket broker"),
    );
    mqtt_options.set_transport(Transport::wss(cert_pem, None, None));
    mqtt_options.set_proxy(Proxy::socks5("127.0.0.1", proxy_port));

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(10).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });
    publish_with_retry(&client, [0x53, 0x35]).await;
    wait_for_at_least(&publish_count, 1, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(eventloop_task.await.is_err());
    server_task.await.unwrap();
    proxy_task.await.unwrap();
}

#[cfg(feature = "use-native-tls")]
#[tokio::test]
async fn wss_client_publishes_over_native_tls_websocket() {
    let (tls_acceptor, cert_pem) = make_native_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let publish_count = Arc::new(AtomicUsize::new(0));
    let server_publish_count = Arc::clone(&publish_count);

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls_stream = tls_acceptor.accept(stream).await.unwrap();

        let mut websocket = accept_hdr_async(tls_stream, websocket_handshake_callback)
            .await
            .unwrap();
        process_websocket_connection(&mut websocket, &server_publish_count, None).await;
    });

    let mut mqtt_options = MqttOptions::new(
        "wss-native-adapter-test",
        Broker::websocket(format!("ws://localhost:{port}/mqtt")).expect("valid websocket broker"),
    );
    mqtt_options.set_transport(Transport::wss_with_config(TlsConfiguration::simple_native(
        cert_pem, None,
    )));
    mqtt_options.set_keep_alive(2);

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(20).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });

    for index in 0..10 {
        publish_with_retry(&client, [0xCD, index]).await;
    }

    wait_for_at_least(&publish_count, 10, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );
    server_task.await.unwrap();

    assert_eq!(publish_count.load(Ordering::SeqCst), 10);
}

#[cfg(all(
    feature = "use-rustls-no-provider",
    any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc")
))]
#[tokio::test]
async fn wss_client_reconnects_and_delivers_all_messages() {
    let (tls_acceptor, cert_pem) = make_rustls_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let connection_count = Arc::new(AtomicUsize::new(0));
    let received_count = Arc::new(AtomicUsize::new(0));

    let server_connection_count = Arc::clone(&connection_count);
    let server_received_count = Arc::clone(&received_count);

    let server_task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let this_connection = server_connection_count.fetch_add(1, Ordering::SeqCst) + 1;
            let tls_stream = tls_acceptor.accept(stream).await.unwrap();
            let mut websocket = accept_hdr_async(tls_stream, websocket_handshake_callback)
                .await
                .unwrap();

            let close_after_publish_count =
                (this_connection == 1).then_some(FIRST_CONNECTION_MESSAGES);
            process_websocket_connection(
                &mut websocket,
                &server_received_count,
                close_after_publish_count,
            )
            .await;

            if server_received_count.load(Ordering::SeqCst) >= TOTAL_MESSAGES {
                break;
            }
        }
    });

    let mut mqtt_options = MqttOptions::new(
        "wss-adapter-reconnect-test",
        Broker::websocket(format!("ws://localhost:{port}/mqtt")).expect("valid websocket broker"),
    );
    mqtt_options.set_transport(Transport::wss(cert_pem, None, None));
    mqtt_options.set_keep_alive(2);

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(100).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });

    for index in 0..FIRST_CONNECTION_MESSAGES {
        publish_with_retry(&client, [0xEF, index as u8]).await;
    }

    wait_for_at_least(
        &received_count,
        FIRST_CONNECTION_MESSAGES,
        Duration::from_secs(10),
    )
    .await;

    wait_for_at_least(&connection_count, 2, Duration::from_secs(10)).await;

    for index in FIRST_CONNECTION_MESSAGES..TOTAL_MESSAGES {
        publish_with_retry(&client, [0xEF, index as u8]).await;
    }

    wait_for_at_least(&received_count, TOTAL_MESSAGES, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );

    server_task.await.unwrap();

    assert_eq!(received_count.load(Ordering::SeqCst), TOTAL_MESSAGES);
    assert!(connection_count.load(Ordering::SeqCst) >= 2);
}

#[cfg(feature = "use-native-tls")]
#[tokio::test]
async fn wss_client_reconnects_and_delivers_all_messages_over_native_tls_websocket() {
    let (tls_acceptor, cert_pem) = make_native_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let connection_count = Arc::new(AtomicUsize::new(0));
    let received_count = Arc::new(AtomicUsize::new(0));

    let server_connection_count = Arc::clone(&connection_count);
    let server_received_count = Arc::clone(&received_count);

    let server_task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let this_connection = server_connection_count.fetch_add(1, Ordering::SeqCst) + 1;
            let tls_stream = tls_acceptor.accept(stream).await.unwrap();
            let mut websocket = accept_hdr_async(tls_stream, websocket_handshake_callback)
                .await
                .unwrap();

            let close_after_publish_count =
                (this_connection == 1).then_some(FIRST_CONNECTION_MESSAGES);
            process_websocket_connection(
                &mut websocket,
                &server_received_count,
                close_after_publish_count,
            )
            .await;

            if server_received_count.load(Ordering::SeqCst) >= TOTAL_MESSAGES {
                break;
            }
        }
    });

    let mut mqtt_options = MqttOptions::new(
        "wss-native-adapter-reconnect-test",
        Broker::websocket(format!("ws://localhost:{port}/mqtt")).expect("valid websocket broker"),
    );
    mqtt_options.set_transport(Transport::wss_with_config(TlsConfiguration::simple_native(
        cert_pem, None,
    )));
    mqtt_options.set_keep_alive(2);

    let (client, mut eventloop) = AsyncClient::builder(mqtt_options).capacity(100).build();
    let eventloop_task = tokio::spawn(async move {
        loop {
            drop(eventloop.poll().await);
        }
    });

    for index in 0..FIRST_CONNECTION_MESSAGES {
        publish_with_retry(&client, [0xAB, index as u8]).await;
    }

    wait_for_at_least(
        &received_count,
        FIRST_CONNECTION_MESSAGES,
        Duration::from_secs(10),
    )
    .await;

    wait_for_at_least(&connection_count, 2, Duration::from_secs(10)).await;

    for index in FIRST_CONNECTION_MESSAGES..TOTAL_MESSAGES {
        publish_with_retry(&client, [0xAB, index as u8]).await;
    }

    wait_for_at_least(&received_count, TOTAL_MESSAGES, Duration::from_secs(10)).await;

    eventloop_task.abort();
    assert!(
        eventloop_task.await.is_err(),
        "eventloop task should be aborted"
    );

    server_task.await.unwrap();

    assert_eq!(received_count.load(Ordering::SeqCst), TOTAL_MESSAGES);
    assert!(connection_count.load(Ordering::SeqCst) >= 2);
}
