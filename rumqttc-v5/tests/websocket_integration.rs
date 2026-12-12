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
use rumqttc::PublishOptions;
#[cfg(feature = "use-native-tls")]
use rumqttc::TlsConfiguration;
use rumqttc::Transport;
use rumqttc::mqttbytes::v5::{ConnAck, ConnAckProperties, ConnectReturnCode, Packet};
use rumqttc::{
    AsyncClient, Broker, Event, EventLoop, MqttOptions, QoS, RedirectClientId, RedirectDecision,
    RedirectPolicy, RedirectTargetProfile,
};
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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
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

const MAX_PACKET_SIZE: u32 = 1024 * 1024;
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
    packet.write(&mut buffer, Some(MAX_PACKET_SIZE)).unwrap();
    buffer.to_vec()
}

fn connack_properties_with_server_reference(server_reference: String) -> ConnAckProperties {
    ConnAckProperties {
        session_expiry_interval: None,
        receive_max: None,
        max_qos: None,
        retain_available: None,
        max_packet_size: None,
        assigned_client_identifier: None,
        topic_alias_max: None,
        reason_string: None,
        user_properties: Vec::new(),
        wildcard_subscription_available: None,
        subscription_identifiers_available: None,
        shared_subscription_available: None,
        server_keep_alive: None,
        response_information: None,
        server_reference: Some(server_reference),
        authentication_method: None,
        authentication_data: None,
    }
}

#[allow(clippy::result_large_err)]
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
                    match Packet::read(&mut bytes, Some(MAX_PACKET_SIZE)).unwrap() {
                        Packet::Connect(_, _, _) => {
                            send_packet(
                                websocket,
                                Packet::ConnAck(ConnAck {
                                    session_present: false,
                                    code: ConnectReturnCode::Success,
                                    properties: None,
                                }),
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
                        Packet::Disconnect(_) => return,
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
        "ws-adapter-test-v5",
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

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn mqtt_redirect_to_websocket_preserves_the_advertised_request_target() {
    let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_port = redirect_listener.local_addr().unwrap().port();
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let advertised = format!("ws://127.0.0.1:{redirect_port}/mqtt/v5/%7etenant?region=sa%2fbr");

    let origin_task = tokio::spawn({
        let advertised = advertised.clone();
        async move {
            let (mut stream, _) = origin_listener.accept().await.unwrap();
            let mut connect = [0_u8; 1024];
            let _ = stream.read(&mut connect).await.unwrap();
            let connack = ConnAck {
                session_present: false,
                code: ConnectReturnCode::UseAnotherServer,
                properties: Some(connack_properties_with_server_reference(advertised)),
            };
            stream
                .write_all(&encode_packet(Packet::ConnAck(connack)))
                .await
                .unwrap();
        }
    });

    let (target_tx, target_rx) = flume::bounded(1);
    let websocket_task = tokio::spawn(async move {
        let (stream, _) = redirect_listener.accept().await.unwrap();
        let mut websocket =
            accept_hdr_async(stream, move |request: &Request, mut response: Response| {
                target_tx.send(request.uri().to_string()).unwrap();
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
                Ok(response)
            })
            .await
            .unwrap();
        let publish_counter = AtomicUsize::new(0);
        process_websocket_connection(&mut websocket, &publish_counter, None).await;
    });

    let policy = RedirectPolicy::try_new(std::num::NonZeroUsize::new(1).unwrap(), |context| {
        let reference = context
            .references
            .first()
            .cloned()
            .ok_or(rumqttc::RedirectTargetError::NoTarget)?;
        let profile = RedirectTargetProfile::isolated(reference, Transport::ws())?
            .client_id(RedirectClientId::Reuse);
        Ok(RedirectDecision::follow(profile))
    });
    let mut options = MqttOptions::new("redirect-websocket", Broker::tcp("127.0.0.1", origin_port));
    options.set_redirect_policy(policy);
    let mut eventloop = EventLoop::new(options, 10);

    timeout(Duration::from_secs(5), async {
        loop {
            if matches!(eventloop.poll().await.unwrap(), Event::Redirect(_)) {
                break;
            }
        }
        loop {
            if matches!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::ConnAck(_))
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(
        target_rx.recv_async().await.unwrap(),
        "/mqtt/v5/%7etenant?region=sa%2fbr"
    );
    origin_task.await.unwrap();
    websocket_task.abort();
}

#[cfg(any(feature = "use-rustls-no-provider", feature = "use-native-tls"))]
async fn follow_secure_websocket_redirect(
    advertised: String,
    transport: Transport,
    target_rx: flume::Receiver<String>,
    websocket_task: tokio::task::JoinHandle<()>,
    expected_target: &str,
) {
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let origin_task = tokio::spawn({
        let advertised = advertised.clone();
        async move {
            let (mut stream, _) = origin_listener.accept().await.unwrap();
            let mut connect = [0_u8; 1024];
            let _ = stream.read(&mut connect).await.unwrap();
            let connack = ConnAck {
                session_present: false,
                code: ConnectReturnCode::UseAnotherServer,
                properties: Some(connack_properties_with_server_reference(advertised)),
            };
            stream
                .write_all(&encode_packet(Packet::ConnAck(connack)))
                .await
                .unwrap();
        }
    });

    let policy = RedirectPolicy::try_new(std::num::NonZeroUsize::new(1).unwrap(), move |context| {
        let reference = context
            .references
            .first()
            .cloned()
            .ok_or(rumqttc::RedirectTargetError::NoTarget)?;
        let profile = RedirectTargetProfile::isolated(reference, transport.clone())?
            .client_id(RedirectClientId::Reuse);
        Ok(RedirectDecision::follow(profile))
    });
    let mut options = MqttOptions::new("secure-redirect", Broker::tcp("127.0.0.1", origin_port));
    options.set_redirect_policy(policy);
    let mut eventloop = EventLoop::new(options, 10);

    timeout(Duration::from_secs(5), async {
        loop {
            if matches!(eventloop.poll().await.unwrap(), Event::Redirect(_)) {
                break;
            }
        }
        loop {
            if matches!(
                eventloop.poll().await.unwrap(),
                Event::Incoming(Packet::ConnAck(_))
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(target_rx.recv_async().await.unwrap(), expected_target);
    origin_task.await.unwrap();
    websocket_task.abort();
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
#[allow(clippy::result_large_err)]
async fn mqtt_redirect_to_rustls_websocket_preserves_the_advertised_request_target() {
    let (tls_acceptor, cert_pem) = make_rustls_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (target_tx, target_rx) = flume::bounded(1);
    let websocket_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls_stream = tls_acceptor.accept(stream).await.unwrap();
        let mut websocket = accept_hdr_async(
            tls_stream,
            move |request: &Request, mut response: Response| {
                target_tx.send(request.uri().to_string()).unwrap();
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
                Ok(response)
            },
        )
        .await
        .unwrap();
        let publish_counter = AtomicUsize::new(0);
        process_websocket_connection(&mut websocket, &publish_counter, None).await;
    });

    follow_secure_websocket_redirect(
        format!("wss://localhost:{port}/mqtt/v5?tenant=rustls%2fsa"),
        Transport::wss(cert_pem, None, None),
        target_rx,
        websocket_task,
        "/mqtt/v5?tenant=rustls%2fsa",
    )
    .await;
}

#[cfg(feature = "use-native-tls")]
#[tokio::test]
#[allow(clippy::result_large_err)]
async fn mqtt_redirect_to_native_tls_websocket_preserves_the_advertised_request_target() {
    let (tls_acceptor, cert_pem) = make_native_wss_acceptor_and_ca();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (target_tx, target_rx) = flume::bounded(1);
    let websocket_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls_stream = tls_acceptor.accept(stream).await.unwrap();
        let mut websocket = accept_hdr_async(
            tls_stream,
            move |request: &Request, mut response: Response| {
                target_tx.send(request.uri().to_string()).unwrap();
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", "mqtt".parse().unwrap());
                Ok(response)
            },
        )
        .await
        .unwrap();
        let publish_counter = AtomicUsize::new(0);
        process_websocket_connection(&mut websocket, &publish_counter, None).await;
    });

    follow_secure_websocket_redirect(
        format!("wss://localhost:{port}/mqtt/v5?tenant=native%2fsa"),
        Transport::wss_with_config(TlsConfiguration::simple_native(cert_pem, None)),
        target_rx,
        websocket_task,
        "/mqtt/v5?tenant=native%2fsa",
    )
    .await;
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
        "wss-adapter-test-v5",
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
        "wss-native-adapter-test-v5",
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
        "wss-adapter-reconnect-test-v5",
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
        "wss-native-adapter-reconnect-test-v5",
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
