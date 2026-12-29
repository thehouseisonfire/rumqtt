# Migrating from upstream rumqttc

This guide is for applications that already use upstream `rumqttc` and want to
port to this fork. It focuses on intentional public API differences that affect
normal client code.

This is not a compatibility promise for every upstream release. The examples
below were checked against this repository's public API. Old snippets are shown
only to identify common upstream patterns; use the replacement snippets as the
compile-checked fork style.

## Packages and MQTT versions

The published package names are suffixed because the unsuffixed names are not
owned by this fork:

```toml
# MQTT 5 facade; re-exports rumqttc-v5-next
rumqttc = { package = "rumqttc-next", version = "0.35.0" }

# MQTT 5 explicit package
rumqttc = { package = "rumqttc-v5-next", version = "0.35.0" }

# MQTT 3.1.1 explicit package
rumqttc = { package = "rumqttc-v4-next", version = "0.35.0" }
```

Each package's library target is still named `rumqttc`, so Rust imports remain
familiar:

```rust
use rumqttc::{AsyncClient, MqttOptions, PublishOptions, QoS};
```

Use `rumqttc-v4-next` for MQTT 3.1.1. Use `rumqttc-v5-next` or the
`rumqttc-next` facade for MQTT 5. MQTT 5-only APIs such as properties, enhanced
auth, topic aliases, and broker session resume policies are not available in the
v4 crate.

## Client construction

Upstream code commonly constructs clients directly:

```rust,ignore
let (client, eventloop) = AsyncClient::new(options, 10);
let (client, connection) = Client::new(options, 10);
```

This fork uses builders. `build_async()` was removed; use `build()` for both
sync and async builders.

```rust
use rumqttc::{AsyncClient, Client, MqttOptions};

let options = MqttOptions::new("client-id", "localhost");
let (_client, _eventloop) = AsyncClient::builder(options).capacity(10).build();

let options = MqttOptions::new("client-id-sync", "localhost");
let (_client, _connection) = Client::builder(options).capacity(10).build();
```

If an unbounded request channel is intentional, use `.unbounded()` explicitly.

## Synchronous receive

Use `Connection::try_recv()` to drive MQTT and check for events without waiting.
Call it regularly to service I/O and keep-alive timers. Use
`Connection::recv_timeout(duration)` when synchronous code needs a bounded wait.
Both methods preserve the pending MQTT operation and its protocol deadlines.
The next receive call or iterator step resumes that operation. Use and drop the
connection from synchronous code.

```rust
use rumqttc::{Client, MqttOptions, RecvTimeoutError};
use std::time::Duration;

let options = MqttOptions::new("client-id-sync", "localhost");
let (_client, mut connection) = Client::builder(options).capacity(10).build();

loop {
    match connection.recv_timeout(Duration::from_millis(100)) {
        Ok(Ok(event)) => println!("{event:?}"),
        Err(RecvTimeoutError::Timeout { .. }) => {
            // Do other synchronous work before resuming the receive.
        }
        Ok(Err(error)) => {
            eprintln!("MQTT connection error: {error}");
            break;
        }
        Err(RecvTimeoutError::Disconnected) => break,
    }
}
```

Replace reads of the public `connection.eventloop` field with
`connection.eventloop()`. Use `connection.eventloop_mut()` to configure or
modify it. Both accessors return `None` while a poll is suspended after a
receive timeout or `TryRecvError::Empty`. Resume the poll before accessing the
event loop.

To take ownership, use `connection.try_into_parts()`. It yields the event loop
and its Tokio runtime when the loop is available, or returns the connection
when a poll is pending. Once the connection has driven the loop, use the
returned runtime to continue driving its existing I/O and timers. To supply
your own runtime, extract the loop before the first receive or build an
`AsyncClient`.

### Thread-local connections

A timed receive can leave a custom connector future pending. If that future or
another resource owned by the connection needs a Tokio context during
destruction, explicitly drop the connection from synchronous code before the
thread exits. Automatic thread-local cleanup can run after Tokio has destroyed
its context. A destructor that calls `tokio::runtime::Handle::current()` at that
point panics and can abort the process. Rust provides no portable destruction
order between separate thread-local values.

Use local ownership when possible so the connection is dropped as the worker
function returns. If you store it in a thread-local slot, take it out and drop it
in the worker's shutdown path.

```rust
use rumqttc::Connection;
use std::cell::RefCell;

thread_local! {
    static CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

// Run on the owning thread before it exits.
drop(CONNECTION.take());
```

A queued MQTT disconnect is processed by the event loop and can wait behind
connection establishment. Dropping the connection releases the pending poll
in its runtime context without waiting for the MQTT exchange.

## Publishing

Publish methods now take the payload before a `PublishOptions` value. The
separate byte/property variants were folded into one API.
MQTT v4 and v5 share one `QoS` type; replace per-protocol trait implementations
with one implementation for the shared type.

Old upstream style:

```rust,ignore
client.publish("devices/1/status", QoS::AtLeastOnce, false, "online").await?;
client.publish_bytes("devices/1/status", QoS::AtLeastOnce, true, bytes).await?;
client.publish_with_properties(topic, QoS::AtLeastOnce, false, payload, properties).await?;
```

New fork style:

```rust
use rumqttc::{AsyncClient, MqttOptions, PublishOptions, QoS};

async fn publish_examples() -> Result<(), rumqttc::ClientError> {
    let options = MqttOptions::new("publisher", "localhost");
    let (client, _eventloop) = AsyncClient::builder(options).capacity(10).build();

    client
        .publish(
            "devices/1/status",
            "online",
            PublishOptions::new(QoS::AtLeastOnce),
        )
        .await?;

    client
        .publish(
            "devices/1/status",
            vec![1, 2, 3],
            PublishOptions::exactly_once().retained(),
        )
        .await?;

    Ok(())
}
```

`PublishOptions` has convenience constructors:

```rust
use rumqttc::{PublishOptions, QoS};

let qos0 = PublishOptions::at_most_once();
let qos1 = PublishOptions::at_least_once();
let qos2_retained = PublishOptions::new(QoS::ExactlyOnce).retained();
```

Options can be named and reused as publish policies. Use `retained()` when the
policy is always retained and `retain(bool)` when it is selected dynamically:

```rust,ignore
let telemetry = PublishOptions::new(QoS::AtLeastOnce);
let state = PublishOptions::new(QoS::AtLeastOnce).retained();
let dynamic = PublishOptions::new(QoS::AtLeastOnce).retain(is_retained);

client.publish("telemetry/temp", temp, telemetry).await?;
client.publish("state/online", "true", state).await?;
client.publish("dynamic/topic", payload, dynamic).await?;
```

Accepted payloads include `&str`, `String`, `&[u8]`, `[u8; N]`, `Vec<u8>`, and
`bytes::Bytes`.

## MQTT 5 publish properties

In the MQTT 5 crate, publish properties are attached to `PublishOptions`.

```rust
use bytes::Bytes;
use rumqttc::mqttbytes::v5::PublishProperties;
use rumqttc::{AsyncClient, MqttOptions, PublishOptions, QoS};

async fn publish_with_properties() -> Result<(), rumqttc::ClientError> {
    let options = MqttOptions::new("v5-publisher", "localhost");
    let (client, _eventloop) = AsyncClient::builder(options).capacity(10).build();

    let properties = PublishProperties {
        payload_format_indicator: Some(1),
        content_type: Some("application/json".into()),
        correlation_data: Some(Bytes::from_static(b"request-7")),
        user_properties: vec![("source".into(), "migration-guide".into())],
        ..Default::default()
    };

    client
        .publish(
            "devices/1/status",
            br#"{"online":true}"#,
            PublishOptions::at_least_once().properties(properties),
        )
        .await?;

    Ok(())
}
```

## Authentication

Authentication is represented by version-specific `ConnectAuth` enums rather
than an `Option<Login>`-style accessor. Empty strings or empty byte buffers are
not used to infer field presence.
Use `auth()` in place of the removed `credentials()` getter.

Username/password:

```rust
use rumqttc::{ConnectAuth, MqttOptions};

let mut options = MqttOptions::new("auth-client", "localhost");
options.set_credentials("user", "password");

assert!(matches!(
    options.auth(),
    ConnectAuth::UsernamePassword { username, .. } if username == "user"
));
```

Username only:

```rust
use rumqttc::{ConnectAuth, MqttOptions};

let mut options = MqttOptions::new("auth-client", "localhost");
options.set_username("user");

assert_eq!(
    options.auth(),
    &ConnectAuth::Username {
        username: "user".into(),
    }
);
```

MQTT 5 also allows password-only CONNECT authentication:

```rust
use rumqttc::{ConnectAuth, MqttOptions};

let mut options = MqttOptions::new("auth-client", "localhost");
options.set_password("token");

assert!(matches!(options.auth(), ConnectAuth::Password { .. }));
```

Use `set_auth(...)` when constructing the enum directly and `clear_auth()` to
remove CONNECT auth fields.

## TLS and secure transports

Secure URL schemes are not implicit transport selectors in this fork.
`mqtts://`, `ssl://`, and `wss://` URLs are rejected by URL parsing. Configure
the broker address and transport separately.

TLS over TCP:

```rust,ignore
use rumqttc::{MqttOptions, TlsConfiguration, Transport};

let mut options = MqttOptions::new("tls-client", ("broker.example.com", 8883));
options.set_transport(Transport::tls_with_config(
    TlsConfiguration::default_rustls(),
));
```

### Migrating from `use-native-tls`

Rustls is now the built-in TLS engine in the v4 and v5 Rust clients and the
`rumqttc-next` facade.

- Replace `default_native()` with `try_default_rustls()` for system CA trust.
  For OS certificate policy on supported platforms, enable
  `rustls-platform-verifier` and use `try_rustls_with_platform_verifier(None)`.
- The default Rustls build negotiates TLS 1.3. For a TLS 1.2-only broker,
  explicitly enable `tokio-rustls/tls12` in your application as shown in the
  [TLS recipe](docs/recipes/tls.md#tls-12-brokers), or keep your native engine
  through `custom-tls`. This applies to both Rustls trust configurations.
- Replace `simple_native(...)` with `try_rustls_with_pem_roots(...)` for
  PEM-only CA trust. To preserve system CA trust alongside your custom CA,
  build a Rustls `ClientConfig` with both sets of roots and pass it through
  `TlsConfiguration::Rustls`. To migrate a PKCS#12 identity, provision its
  certificate chain and private key as PEM.
- Replace `TlsConfiguration::NativeConnector` with
  `TlsConfiguration::Connector(Arc::new(adapter))` when a deployment requires
  a native TLS engine. Enable `custom-tls` with default Cargo features disabled
  to supply an engine without pulling in Rustls. Implement
  `TlsHandshakeConnector` using the existing connected stream, verify the
  supplied server name, and finish authentication before returning the stream.

## WebSocket and WSS

Wrapper-core adds defaulted `CommonConfig::websocket_handshake`; exhaustive
Rust struct literals need this field. See the wrapper-core and C README guides
for asynchronous handshake preparation. Explicit authority overrides synchronize
the URI and Host without changing TCP/proxy routing or TLS identity. Method and
HTTP version edits remain unavailable.

Upstream `rumqttc 0.25.x` reads a WebSocket URL from its string broker address,
so changing only the transport is sufficient there. In this fork the
WebSocket URL is part of `Broker`; a `(host, port)` broker is always a TCP
broker. This upstream-style translation is therefore invalid:

```rust,ignore
use rumqttc::{MqttOptions, Transport};

let mut options = MqttOptions::new("ws-client", ("broker.example.com", 8080));
options.set_transport(Transport::ws());
```

Use `Broker::websocket(...)` for plain WebSocket instead:

```rust,ignore
use rumqttc::{Broker, MqttOptions, Transport};

let mut options = MqttOptions::new(
    "ws-client",
    Broker::websocket("ws://broker.example.com:8080/mqtt")?,
);
options.set_transport(Transport::ws());
```

Pairing a TCP broker with `Transport::Ws` or `Transport::Wss` returns
`BrokerTransportMismatch`. Use `MqttOptions::validate()` to reject the mismatch
before polling. The fallible builders call this validation automatically:

```rust,ignore
use rumqttc::{ConfigError, MqttOptions, Transport};

let mut options = MqttOptions::new(
    "ws-client",
    ("broker.example.com", 8080),
);
options.set_transport(Transport::ws());

assert_eq!(
    options.validate(),
    Err(ConfigError::BrokerTransportMismatch),
);
```

For secure WebSocket, prefer the combined constructor. It accepts the endpoint
in its natural `wss://` form and requires an explicit TLS backend:

```rust,ignore
use rumqttc::{MqttOptions, TlsConfiguration};

let options = MqttOptions::websocket_with_tls_config(
    "wss-client",
    "wss://broker.example.com/mqtt",
    TlsConfiguration::default_rustls(),
)?;
```

For lower-level overrides, `Broker::websocket("ws://...")` plus
`Transport::wss_with_config(...)` remains supported. The direct
`Broker::websocket("wss://...")` call returns
`OptionError::WssRequiresExplicitTransport`; use the combined constructor
above when retaining a `wss://` URL is important.

## Proxy and custom sockets

Enable `http-proxy` or `socks-proxy` for only the required protocol, or `proxy`
as a compatibility umbrella that enables both. Then configure the proxy on
`MqttOptions`:

The previously stable `proxy` feature enabled only HTTP(S) proxying. It now also
enables SOCKS5 proxying and therefore pulls in the dependencies required by
both implementations. Existing users that only need HTTP(S) proxy support
should replace `proxy` with `http-proxy` in their Cargo features to retain the
previous dependency scope. Use `socks-proxy` when only SOCKS5 support is needed.

```rust,ignore
use rumqttc::{MqttOptions, Proxy};

let mut options = MqttOptions::new("proxy-client", "broker.example.com");
options.set_proxy(
    Proxy::http("127.0.0.1", 8080)
        .with_credentials("proxy-user", "proxy-password"),
);
```

For custom base socket creation, use `set_socket_connector`. The connector runs
before optional proxy, TLS, or WebSocket layers managed by `MqttOptions`.

```rust
use rumqttc::MqttOptions;

let mut options = MqttOptions::new("socket-client", "localhost");
options.set_socket_connector(|host, network_options| async move {
    rumqttc::default_socket_connect(host, network_options).await
});
```

If your connector already performs TLS or proxy work, configure `MqttOptions` so
those layers are not applied twice.

## Constructing PUBLISH packets

The v4 and v5 `Publish` structs include a local `delivery_id`. Constructors
set it to `None`. Add `delivery_id: None` to explicit packet literals and use
`..` in patterns that only inspect the MQTT fields. The codec ignores this
field when writing and leaves it empty when reading. The client sets it
when delivering a manual-ACK message.

## Manual acknowledgement

Manual acknowledgement is configured through `AckMode`.

Old upstream style:

```rust,ignore
options.set_manual_acks(true);
```

New fork style:

```rust
use rumqttc::{AckMode, MqttOptions};

let mut options = MqttOptions::new("manual-ack-client", "localhost");
options.set_ack_mode(AckMode::Manual);
assert_eq!(options.ack_mode(), AckMode::Manual);
```

In manual mode, applications must acknowledge every incoming QoS 1 or QoS 2
publish. The simple path is `client.ack(&publish)`. Use `prepare_delivery_ack`
and `ack_delivery` for deferred work. MQTT 5 applications can customize reason
codes and properties through `DeliveryAck::packet_mut`. The raw `prepare_ack`
and `manual_ack` APIs require a matching delivery in the event loop's adopted
state at submission time.
See the [manual ACK recipe](docs/recipes/manual-acks.md) for handle lifetimes.

## Topic aliases in MQTT 5

Automatic outgoing topic aliases are disabled by default. The old boolean-style
automatic alias setting was replaced by `TopicAliasPolicy`.

```rust
use rumqttc::{MqttOptions, TopicAliasPolicy};

let mut options = MqttOptions::new("alias-client", "localhost");
options.set_topic_alias_policy(TopicAliasPolicy::Monotonic);
options.set_topic_alias_max(Some(16));
```

`TopicAliasPolicy::Monotonic` assigns aliases until the broker-supported limit
is reached. `TopicAliasPolicy::Lru` can recycle automatically assigned aliases.
Manual aliases remain possible through MQTT 5 `PublishProperties`:

```rust
use rumqttc::mqttbytes::v5::PublishProperties;
use rumqttc::{PublishOptions, QoS};

let properties = PublishProperties {
    topic_alias: Some(1),
    ..Default::default()
};

let options = PublishOptions::at_most_once().properties(properties);
```

## MQTT 5 connect and session properties

The v5 crate exposes common CONNECT properties directly on `MqttOptions`:

```rust
use rumqttc::MqttOptions;

let mut options = MqttOptions::new("v5-client", "localhost");
options.set_clean_start(false);
options.set_session_expiry_interval(Some(3600));
options.set_receive_maximum(Some(32));
options.set_topic_alias_max(Some(16));
options.set_user_properties(vec![("app".into(), "bridge".into())]);
```

For complete control, build and set `ConnectProperties` with
`set_connect_properties(...)`.

## Persistent sessions and reconnect behavior

The event loop still makes progress only while `connection.iter()` or
`eventloop.poll()` is driven. Automatic reconnect happens by continuing to poll
after connection errors that are recoverable.

For MQTT 3.1.1 persistent sessions, use a stable client ID and
`clean_session(false)`:

```rust
use rumqttc::{MqttOptions, SessionMode};

let mut options = MqttOptions::new("stable-v4-client", "localhost");
options.set_clean_session(false);

let mut equivalent = MqttOptions::new("stable-v4-client", "localhost");
equivalent.set_session_mode(SessionMode::Persistent);
```

For MQTT 5 persistent sessions, use `clean_start(false)` and a non-zero session
expiry interval, or use `SessionMode::Persistent`:

```rust
use rumqttc::{MqttOptions, SessionMode};

let mut options = MqttOptions::new("stable-v5-client", "localhost");
options.set_clean_start(false);
options.set_session_expiry_interval(Some(3600));

let mut persistent = MqttOptions::new("stable-v5-client", "localhost");
persistent.set_session_mode(SessionMode::Persistent);
```

For restart-safe local session resume, configure a `SessionStore` with
`set_session_store(...)` or builder `.session_store(...)`. The client crate
provides the trait, scoped `SessionStoreKey`, persisted data model, and
canonical `PersistedSession::encode`/`decode` helpers; application code owns
durable storage layout. Use `set_session_store_scope(...)` when one store is
shared across brokers, tenants, environments, or connection profiles that may
reuse the same MQTT Client Identifier. See:

- `session-store-file/adapter/examples/persistent_session_file_store_v4.rs`
- `session-store-file/adapter/examples/persistent_session_file_store_v5.rs`
- `session-store-file/adapter/examples/persistent_session_file_store_dual.rs`

MQTT 5 defaults to strict broker session reconciliation. If a newly constructed
client has no matching local session state and the broker returns
`Session Present = 1`, strict mode rejects that broker-only resume. Applications
that intentionally accept broker-retained messages without local in-flight state
can opt in:

```rust
use rumqttc::{BrokerSessionResumePolicy, MqttOptions};

let mut options = MqttOptions::new("stable-v5-client", "localhost");
options.set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly);
```

## Disconnect configuration

Ordinary `disconnect()`, `disconnect_with_timeout(timeout)`, and `disconnect_now()`
remain unchanged, including their blocking and `try_` forms. Configured calls use
`DisconnectOptions` on both MQTT versions. Reason codes and properties are MQTT 5-only.

The v5 properties-specific methods have been removed. Map their behavior as follows:

| Previous method family (including `try_`) | Replacement options and entry point |
| --- | --- |
| `disconnect_with_properties(reason, properties)` | `disconnect_with(DisconnectOptions::graceful().reason(reason).properties(properties))` |
| `disconnect_with_properties_timeout(reason, properties, timeout)` | `disconnect_with(DisconnectOptions::graceful_with_timeout(timeout).reason(reason).properties(properties))` |
| `disconnect_now_with_properties(reason, properties)` | `disconnect_with(DisconnectOptions::immediate().reason(reason).properties(properties))` |
| `disconnect_after_queued_with_properties(reason, properties)` | `disconnect_after_queued_with(OrderedDisconnectOptions::new().reason(reason).properties(properties))` |
| `disconnect_after_queued_with_properties_timeout(reason, properties, timeout)` | `disconnect_after_queued_with(OrderedDisconnectOptions::new().timeout(timeout).reason(reason).properties(properties))` |

Use `try_disconnect_with` or `try_disconnect_after_queued_with` for nonblocking
admission. Async clients await admission; blocking clients return a `Result` directly.
Reason and properties setters are independent: setting only a reason leaves properties
absent, and setting only properties preserves the normal-disconnection reason.
Immediate options do not expose a drain-timeout setter.

Ordinary configured disconnects return admission confirmation only. Their graceful
timeouts begin when the event loop observes the request. Ordered configuration and
entry points require the opt-in `ordered-shutdown` Cargo feature. They return a
`DisconnectNotice`; await `wait_async()` or call `wait()` separately while another
task/thread drives the event loop. Ordered deadlines start at successful admission.
See the [shutdown recipe](docs/recipes/ordered-shutdown.md) for completion guarantees.

## Removed or renamed APIs

| Upstream-style API or pattern | Fork replacement |
| --- | --- |
| `Client::new(options, cap)` | `Client::builder(options).capacity(cap).build()` |
| `AsyncClient::new(options, cap)` | `AsyncClient::builder(options).capacity(cap).build()` |
| `AsyncClientBuilder::build_async()` | `AsyncClientBuilder::build()` |
| `publish(topic, qos, retain, payload)` | `publish(topic, payload, PublishOptions::new(qos))` plus retain setters |
| `publish_bytes(...)` | `publish(..., bytes_or_vec, PublishOptions::...)` |
| v5 `publish_with_properties(...)` | `publish(..., payload, PublishOptions::new(qos).properties(properties))` |
| `set_manual_acks(bool)` | `set_ack_mode(AckMode::{Automatic, Manual})` |
| `manual_acks()` | `ack_mode()` |
| `credentials() -> Option<Login>` | `auth() -> &ConnectAuth` |
| implicit `mqtts://`, `ssl://`, `wss://` transport selection | explicit TLS or WSS `set_transport(...)` |
| v5 automatic topic alias boolean | `set_topic_alias_policy(TopicAliasPolicy::...)` |

## Common recipes

Basic async MQTT 5 client:

```rust
use rumqttc::{AsyncClient, MqttOptions, PublishOptions, QoS};

async fn run_client() -> Result<(), rumqttc::ClientError> {
    let mut options = MqttOptions::new("device-1", "localhost");
    options.set_keep_alive(30);

    let (client, mut eventloop) = AsyncClient::builder(options).capacity(10).build();
    client.subscribe("devices/1/commands", QoS::AtLeastOnce).await?;
    client
        .publish(
            "devices/1/status",
            "online",
            PublishOptions::at_least_once(),
        )
        .await?;

    tokio::spawn(async move {
        while let Ok(event) = eventloop.poll().await {
            println!("{event:?}");
        }
    });

    Ok(())
}
```

Retained QoS 1 publish:

```rust
use rumqttc::{PublishOptions, QoS};

let options = PublishOptions::new(QoS::AtLeastOnce).retained();
```

MQTT 5 topic alias policy:

```rust
use rumqttc::{MqttOptions, TopicAliasPolicy};

let mut options = MqttOptions::new("alias-client", "localhost");
options.set_topic_alias_policy(TopicAliasPolicy::Lru);
```

Manual ACK setup:

```rust
use rumqttc::{AckMode, MqttOptions};

let mut options = MqttOptions::new("consumer", "localhost");
options.set_ack_mode(AckMode::Manual);
```

The compile-checked migration examples live in:

- `rumqttc-v4/examples/migration_v4.rs`
- `rumqttc-v5/examples/migration_v5.rs`

## Protocol compatibility configuration

Both explicit client crates now expose `ProtocolCompatibility` through
`MqttOptions::protocol_compatibility()`, `protocol_compatibility_mut()`,
`set_protocol_compatibility()`, and the builder's `protocol_compatibility()`.
MQTT 5's existing `broker_session_resume_policy()` getter, setter, and builder
method continue forwarding to the value owned by that object. Existing callers
need no change.

MQTT 3.1.1 adds `SessionPresentMismatchPolicy::{Error, AcceptAsClean}`. The default
remains rejection. The opt-in accepts only a successful clean-session CONNACK
with invalid Session Present=true, resets local state, and clears its checkpoint
before establishment. Raw CONNACK evidence remains unchanged. Use
`diagnostics().session.connack.session_resumed` (after accessing the optional
connection observation) to decide whether to resubscribe, or use the clean-session
option together with the raw flag.

Native wrapper-core adds a defaulted `V4Config::session_present_mismatch_policy`
field and `DiagnosticsSnapshot::connack`. Exhaustive Rust struct literals must
supply the new fields or use `..Default::default()`. Wrapper-core is private
infrastructure with no stable Rust API promise. C support is additive and keeps
existing public record layouts and the ABI line unchanged.
