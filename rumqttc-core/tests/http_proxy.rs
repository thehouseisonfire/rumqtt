#![cfg(feature = "http-proxy")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc_core::{
    DynAsyncReadWrite, HttpProxyError, NetworkOptions, Proxy, ProxyError, SocketConnector,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

fn connector(stream: DuplexStream) -> SocketConnector {
    let stream = Mutex::new(Some(stream));
    Arc::new(move |_, _| {
        let stream = stream.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(Box::new(stream) as _) })
    })
}

async fn read_request(proxy: &mut BufReader<DuplexStream>) -> String {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(proxy.read_line(&mut request).await.unwrap(), 0);
    }
    request
}

#[tokio::test]
async fn authenticated_connect_preserves_tunnel_bytes_and_writes() {
    for broker_host in ["2001:db8::1", "[2001:db8::1]"] {
        let (client, proxy) = tokio::io::duplex(1024);
        let mut proxy = BufReader::new(proxy);
        let server = async {
            assert_eq!(
                read_request(&mut proxy).await,
                concat!(
                    "CONNECT [2001:db8::1]:1883 HTTP/1.1\r\n",
                    "Host: [2001:db8::1]:1883\r\n",
                    "Proxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n",
                )
            );
            proxy
                .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 204")
                .await
                .unwrap();
            tokio::task::yield_now().await;
            proxy
                .write_all(b"\r\nX-Proxy: \xff\r\n\r\n\x20\x02\x00\x00")
                .await
                .unwrap();
            assert_eq!(proxy.read_u8().await.unwrap(), 0xc0);
        };
        let client = async {
            let mut tunnel = Proxy::http("proxy.example", 8080)
                .with_credentials("user", "pass")
                .connect(
                    broker_host,
                    1883,
                    NetworkOptions::new(),
                    Some(connector(client)),
                )
                .await
                .unwrap();
            let mut packet = [0; 4];
            tunnel.read_exact(&mut packet).await.unwrap();
            assert_eq!(packet, [0x20, 0x02, 0x00, 0x00]);
            tunnel.write_u8(0xc0).await.unwrap();
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client, server);
        })
        .await
        .expect("CONNECT must preserve the bytes needed to continue the tunnel");
    }
}

async fn proxy_exchange(
    host: &str,
    expected_host: &str,
    response: &[u8],
) -> Result<DynAsyncReadWrite, ProxyError> {
    let (client, proxy) = tokio::io::duplex(8192);
    let server = async {
        let mut proxy = BufReader::new(proxy);
        assert_eq!(
            read_request(&mut proxy).await,
            format!("CONNECT {expected_host}:1883 HTTP/1.1\r\nHost: {expected_host}:1883\r\n\r\n"),
        );
        proxy.write_all(response).await.unwrap();
    };
    let client = Proxy::http("proxy.example", 8080).connect(
        host,
        1883,
        NetworkOptions::new(),
        Some(connector(client)),
    );
    let (result, ()) = tokio::join!(client, server);
    result
}

#[tokio::test]
async fn connect_preserves_uri_registered_names() {
    for host in [
        "mqtt~local.example",
        "mqtt!$&'()*+,;=.example",
        "mqtt%c3%a9.local.example",
        "xn--caf-dma.example",
    ] {
        assert!(
            proxy_exchange(host, host, b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .is_ok()
        );
    }
}

#[tokio::test]
async fn connect_preserves_raw_unicode_broker_names() {
    for host in ["café.example", "cafe\u{0301}.example", "例え.テスト"] {
        assert!(
            proxy_exchange(host, host, b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .is_ok()
        );
    }
}

#[tokio::test]
async fn connect_preserves_scoped_ipv6_targets() {
    for (host, expected_host) in [
        ("[fe80::1%25]", "[fe80::1%25]"),
        ("[fe80::1%2525]", "[fe80::1%2525]"),
        ("[fe80::1%25eth0]", "[fe80::1%25eth0]"),
        ("fe80::1%25eth0", "[fe80::1%25eth0]"),
        ("[fe80::1%25eth%2D0]", "[fe80::1%25eth%2D0]"),
        ("[fe80::1%eth0]", "[fe80::1%eth0]"),
        ("[fe80::1%eth+0]", "[fe80::1%eth+0]"),
    ] {
        assert!(
            proxy_exchange(host, expected_host, b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .is_ok()
        );
    }
}

#[tokio::test]
async fn connect_accepts_leading_empty_lines_before_the_status() {
    let mut tunnel = proxy_exchange(
        "broker.example",
        "broker.example",
        b"\r\nHTTP/1.1 103 Early Hints\r\n\r\n\r\n\r\nHTTP/1.1 200 OK\r\n\r\n\xff",
    )
    .await
    .unwrap();
    assert_eq!(tunnel.read_u8().await.unwrap(), 0xff);
}

async fn rejected_response(response: &[u8]) -> HttpProxyError {
    let Err(ProxyError::Http(error)) =
        proxy_exchange("broker.example", "broker.example", response).await
    else {
        panic!("expected an HTTP proxy failure");
    };
    error
}

#[tokio::test]
async fn rejected_connect_keeps_the_final_status() {
    let error = rejected_response(
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
    )
    .await;
    assert!(matches!(error, HttpProxyError::Status(407)));
}

#[tokio::test]
async fn connect_distinguishes_invalid_truncated_and_oversized_responses() {
    let malformed = rejected_response(b"HTTP/1.1 200 OK\r\nInvalid Header\r\n\r\n").await;
    assert!(matches!(malformed, HttpProxyError::MalformedResponse));

    let truncated = rejected_response(b"HTTP/1.1 200 OK\r\n").await;
    assert!(matches!(truncated, HttpProxyError::UnexpectedEof));

    let mut oversized = b"HTTP/1.1 200 OK\r\nX-Proxy: ".to_vec();
    oversized.resize(5000, b'x');
    let oversized = rejected_response(&oversized).await;
    assert!(matches!(oversized, HttpProxyError::ResponseHeadersTooLarge));

    let oversized = rejected_response(&b"\r\n".repeat(2048)).await;
    assert!(matches!(oversized, HttpProxyError::ResponseHeadersTooLarge));
}

#[tokio::test]
async fn invalid_targets_never_write_a_connect_request() {
    for host in [
        "",
        "broker:1883",
        "user@broker",
        "broker/path",
        "broker?query",
        "broker#fragment",
        "broker name",
        "café.example:1883",
        "café.example/path",
        "café@example",
        "[café.example]",
        "café\u{00a0}example",
        "café\u{2028}example",
        "café\u{009f}example",
        "café%2é.example",
        "café\r\nX-Injected: yes",
        "broker%2",
        "broker%ZZ",
        "broker\r\nX-Injected: yes",
        "[fe80::1%]",
        "[fe80::1%25eth%2]",
        "[fe80::1%25eth/0]",
        "[fe80::1%25eth@0]",
        "[fe80::1%eth]0]",
        "[fe80::1%eth 0]",
        "[fe80::1%25eth0\r\nX-Injected: yes]",
        "[fe80:::1%25eth0]",
    ] {
        let (client, mut proxy) = tokio::io::duplex(1024);
        let client = async {
            let result = Proxy::http("proxy.example", 8080)
                .connect(host, 1883, NetworkOptions::new(), Some(connector(client)))
                .await;
            assert!(
                matches!(result, Err(ProxyError::Http(HttpProxyError::InvalidTarget))),
                "expected InvalidTarget for {host:?}"
            );
        };
        let server = async {
            assert_eq!(
                proxy.read(&mut [0]).await.unwrap(),
                0,
                "CONNECT wrote bytes for invalid target {host:?}"
            );
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client, server);
        })
        .await
        .unwrap_or_else(|_| panic!("CONNECT did not reject invalid target {host:?} in time"));
    }
}
