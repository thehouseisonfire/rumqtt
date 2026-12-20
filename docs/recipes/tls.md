# TLS Recipes

TLS is configured through `MqttOptions::set_transport(...)`. Secure URL schemes
such as `mqtts://`, `ssl://`, and `wss://` are intentionally not enough by
themselves; configure the TLS transport explicitly so the backend and roots are
unambiguous.

## Rustls With Platform Roots

Use the default `use-rustls` feature for most deployments:

```toml
rumqttc-v5-next = { version = "0.35.0", features = ["use-rustls"] }
```

The compile-checked examples are:

- v4: `rumqttc-v4/examples/tls.rs`
- v5: `rumqttc-v5/examples/tls_v5.rs`

Use this pattern for public CA certificates, managed brokers, and corporate
trust stores already installed on the host.

## TLS 1.2 Brokers

The default Rustls build in both clients and the `rumqttc-next` facade
negotiates TLS 1.3. If your broker supports only TLS 1.2, add this entry
alongside rumqttc in your application's `Cargo.toml`.

```toml
[dependencies]
tokio-rustls = { version = "0.26", default-features = false, features = ["tls12"] }
```

Cargo enables TLS 1.2 on the shared `tokio-rustls` dependency. This works with
both the default Rustls configuration and the OS certificate verifier. If you
need your native TLS engine, use an [application-supplied connector](#application-supplied-tls-engines).

## OS Certificate Verification

On the current development branch, enable `rustls-platform-verifier` alongside
your chosen Rustls crypto provider.
The default `use-rustls` feature selects AWS-LC.

```rust,no_run
use rumqttc::{MqttOptions, TlsConfiguration, Transport};

let mut options = MqttOptions::new("device-id", ("broker.example.com", 8883));
let tls = TlsConfiguration::try_rustls_with_platform_verifier(None)
    .expect("configure platform certificate verification");
options.set_transport(Transport::tls_with_config(tls));
```

The verifier uses OS certificate policy on Windows and Apple platforms. On
Linux and BSD it uses WebPKI with system CAs. Android applications must
[initialize the platform verifier](https://docs.rs/rustls-platform-verifier/latest/rustls_platform_verifier/#android)
before use. Platform verification can perform synchronous I/O during a
handshake. That work can hold a Tokio worker past the connection timeout.

## Custom CA and Client Certificates

Use custom CA bytes when the broker presents a private CA certificate. Add client
certificate and key bytes when the broker requires mutual TLS, such as many AWS
IoT deployments.

The compile-checked examples are:

- v4: `rumqttc-v4/examples/tls2.rs`
- v5: `rumqttc-v5/examples/tls_client_auth_v5.rs`

For rustls, provide PEM bytes:

```rust,no_run
use rumqttc::{MqttOptions, TlsConfiguration, Transport};

let ca = include_bytes!("AmazonRootCA1.pem").to_vec();
let client_cert = include_bytes!("device-certificate.pem.crt").to_vec();
let client_key = include_bytes!("private.pem.key").to_vec();

let mut options = MqttOptions::new("device-id", ("example.iot.region.amazonaws.com", 8883));
options.set_transport(Transport::tls_with_config(TlsConfiguration::Simple {
    ca,
    alpn: None,
    client_auth: Some((client_cert, client_key)),
}));
```

## Application-Supplied TLS Engines

Enable `custom-tls` and implement `TlsHandshakeConnector` for your engine.
Pass it through `TlsConfiguration::Connector`. The callback receives the
connected stream, target server name, port, and connection deadline. It must
authenticate the peer before returning the upgraded stream. This works for
MQTT over TLS and with the `websocket` feature for WSS.

See the [migration guide](../../MIGRATION.md#migrating-from-use-native-tls)
for native connector and PKCS#12 migration.
