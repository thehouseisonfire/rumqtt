# rumqttc-v4-next

[![crates.io page](https://img.shields.io/crates/v/rumqttc-v4-next.svg)](https://crates.io/crates/rumqttc-v4-next)
[![docs.rs page](https://docs.rs/rumqttc-v4-next/badge.svg)](https://docs.rs/rumqttc-v4-next)

`rumqttc-v4-next` is the explicit MQTT 3.1.1 client crate in the rumqtt family.
Use it when you need MQTT 3.1.1 specifically. If you want the default MQTT 5 client, use `rumqttc-next` or `rumqttc-v5-next` instead.

This crate keeps the library target name as `rumqttc` so application code can stay familiar after migrating package names.

Existing upstream `rumqttc` users should see the workspace [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md) for package names,
API changes, and porting recipes.

For production deployment patterns covering TLS, `WebSockets`, proxies,
persistent sessions, reconnect handling, bounded channels, manual ACKs, and
common brokers, see the workspace [recipe guide](https://github.com/thehouseisonfire/rumqtt/blob/main/docs/recipes/README.md).

## Installation

```bash
cargo add rumqttc-v4-next@0.34.0-alpha
```

If the same crate also uses `rumqttc-v5-next`, assign distinct dependency names
because both packages expose a library target named `rumqttc`:

```toml
[dependencies]
rumqttc_v4 = { package = "rumqttc-v4-next", version = "0.34.0-alpha" }
rumqttc_v5 = { package = "rumqttc-v5-next", version = "0.34.0-alpha" }
```

Import them through those names, for example `use rumqttc_v4::MqttOptions` and
`use rumqttc_v5::MqttOptions`.

## Optional session recovery

The `session-recovery` Cargo feature enables the hidden event-loop coordination API
for explicit session abandonment by managed connection owners. It is disabled by
default: builds without it omit the recovery gate and its allocations, identity
copies, poll-time checks, and locking. Ordinary reconnect and session persistence do not
require this feature. Native wrappers enable it automatically and provide the
producer/shutdown coordination required by the recovery API.

## Examples

### Binary MQTT payloads

With a local broker on port 1883, run one example at a time from the workspace root.

```sh
cargo run -p rumqttc-v4-next --example serde
cargo run -p rumqttc-v4-next --example postcard
```

Wincode uses its own derives and fixed-width integers for speed. Postcard uses
Serde derives and varints for smaller payloads here. Both serializers support
`no_std`, and Postcard can encode into a caller-provided slice without allocating.

A simple synchronous publish and subscribe
----------------------------

```rust,no_run
use rumqttc::{MqttOptions, Client, PublishOptions, QoS};
use std::time::Duration;
use std::thread;

let mut mqttoptions = MqttOptions::new("rumqtt-sync", "test.mosquitto.org");
mqttoptions.set_keep_alive(5);

let (mut client, mut connection) = Client::builder(mqttoptions).capacity(10).build();
client.subscribe("hello/rumqtt", QoS::AtMostOnce).unwrap();
thread::spawn(move || for i in 0..10 {
   client.publish("hello/rumqtt", vec![i; i as usize], PublishOptions::new(QoS::AtLeastOnce)).unwrap();
   thread::sleep(Duration::from_millis(100));
});

// Iterate to poll the eventloop for connection progress
for (i, notification) in connection.iter().enumerate() {
    println!("Notification = {:?}", notification);
}
```

Use `connection.try_recv()` to drive the connection and check for events without
waiting. Use `connection.recv_timeout(duration)` to wait up to a deadline.
Any pending MQTT operation resumes on the next receive call. See the
[migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md#synchronous-receive)
for event loop access and nonblocking integration.

A simple asynchronous publish and subscribe
------------------------------

```rust,no_run
use rumqttc::{MqttOptions, AsyncClient, PublishOptions, QoS};
use tokio::{task, time};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() {
let mut mqttoptions = MqttOptions::new("rumqtt-async", "test.mosquitto.org");
mqttoptions.set_keep_alive(5);

let (mut client, mut eventloop) = AsyncClient::builder(mqttoptions).capacity(10).build();
client.subscribe("hello/rumqtt", QoS::AtMostOnce).await.unwrap();

task::spawn(async move {
    for i in 0..10 {
        client.publish("hello/rumqtt", vec![i; i as usize], PublishOptions::new(QoS::AtLeastOnce)).await.unwrap();
        time::sleep(Duration::from_millis(100)).await;
    }
});

while let Ok(notification) = eventloop.poll().await {
    println!("Received = {:?}", notification);
}
}
```

Reusable publish options
------------------------

Name options when the same publish policy is used for multiple messages. The
constructor is non-retained by default, `retained()` is the readable constant
case, and `retain(bool)` supports a runtime choice:

```rust,ignore
let telemetry = PublishOptions::new(QoS::AtLeastOnce);
let state = PublishOptions::new(QoS::AtLeastOnce).retained();
let dynamic = PublishOptions::new(QoS::AtLeastOnce).retain(is_retained);

client.publish("telemetry/temp", temp, telemetry).await?;
client.publish("state/online", "true", state).await?;
client.publish("dynamic/topic", payload, dynamic).await?;
```

Async stream adapter
------------------------------

Enable the `stream` feature to drive the event loop through
`futures_core::Stream` while keeping the same externally-polled behavior.
This is an adapter for APIs and codebases that work with streams; direct
`eventloop.poll()` calls can still be used with `tokio::select!`.
Stream errors other than `ConnectionError::RequestsDone` are non-terminal;
continue polling after an error to allow reconnects. Use fail-fast
`TryStreamExt` combinators only when stopping on the first connection error is
intended.

```rust,ignore
use futures_util::{StreamExt, pin_mut};
use rumqttc::{AsyncClient, ClientError, Event, MqttOptions, Outgoing, QoS};

#[tokio::main(flavor = "current_thread")]
async fn main() {
let mqttoptions = MqttOptions::new("rumqtt-stream", "test.mosquitto.org");
let (client, eventloop) = AsyncClient::builder(mqttoptions).capacity(10).build();

client.subscribe("hello/rumqtt", QoS::AtMostOnce).await.unwrap();

let stream = eventloop.into_stream();
pin_mut!(stream);
let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
pin_mut!(shutdown_rx);
let mut shutdown_requested = false;
let mut disconnecting = false;

loop {
    if shutdown_requested && !disconnecting {
        match client.try_disconnect() {
            Ok(()) => disconnecting = true,
            Err(ClientError::RequestChannelFull(_)) => {}
            Err(error) => panic!("failed to request disconnect: {error}"),
        }
    }

    tokio::select! {
        event = stream.next() => match event {
            Some(Ok(Event::Outgoing(Outgoing::Disconnect))) => break,
            Some(Ok(notification)) => println!("Received = {:?}", notification),
            Some(Err(error)) => eprintln!("Event loop error = {error}"),
            None => break,
        },
        _ = &mut shutdown_rx, if !shutdown_requested => {
            shutdown_requested = true;
        }
    }
}
}
```

Tracked protocol results
------------------------------

Tracked APIs return notices that resolve with MQTT protocol responses:
`publish_tracked(...).wait_async()` returns `PublishResult`,
`subscribe_tracked(...).wait_async()` returns `SubAck`, and
`unsubscribe_tracked(...).wait_async()` returns `UnsubAck`. Use
`wait_completion_async()` when only completion/failure status is needed.

See `examples/tracked_notices.rs` for a runnable async example.

On the synchronous `Client`, `publish_tracked()` waits for queue capacity and
`try_publish_tracked()` returns immediately if the queue is full. Both return a
`PublishNotice` on admission or a `ClientError` if admission fails. The notice
reports failures after admission as `PublishNoticeError`. Dropping the notice
leaves the publish active. Drive `Connection::iter()` on another thread while
waiting for admission or calling `notice.wait()` or `notice.wait_completion()`.
Completion means local transport flush for `QoS` 0, `PUBACK` for `QoS` 1, and
`PUBCOMP` for `QoS` 2. See [the synchronous example](examples/sync_tracked_publish.rs).

Resubscribing after reconnect
------------------------------

The event loop yields `Event::Incoming(Packet::ConnAck(_))` after every
successful connection, including automatic reconnects. If `session_present` is
false, the broker has a fresh session and no longer has the client's
subscriptions. Keep the desired subscription set in the application and reissue
it on those `CONNACK`s.

See `examples/resubscribe_on_reconnect.rs` for a runnable async example.

Structured lifecycle tracing
----------------------------

Enable the `tracing` feature to emit low-frequency structured lifecycle events
under the `rumqttc::lifecycle` target. The crate emits events for connection
attempts, failed attempts, established and lost connections, restored sessions,
prepared replay state, and typed MQTT protocol violations. It does not install a
subscriber; applications remain responsible for choosing and configuring one.

```toml
[dependencies]
rumqttc-v4-next = { version = "0.34.0-alpha", features = ["tracing"] }
```

Enable `tracing-log-compat` instead when tracing events should fall back to
`log::Record`s if no tracing subscriber is active. This enables `tracing/log` on
Cargo's unified dependency graph, and fallback fields are textual rather than
typed. Existing applications that only need the current `log` statements do not
need either feature.

The event schema uses stable primitive classifications such as `protocol`,
`attempt_id`, `connection_generation`, `attempt_in_generation`, `reconnect`,
`phase`, `error_kind`, and `violation_kind`. Human-readable errors are included
separately. Client IDs, broker URLs, topics, payloads, credentials, and user
properties are not recorded. A cancelled `EventLoop::poll()` may leave a
`mqtt.connection_attempt` without a matching terminal event; the next attempt
receives a new `attempt_id`.

Quick overview of features

`ordered-shutdown` is opt-in. Enable it to use the `disconnect_after_queued()`
fence APIs and `DisconnectNotice`; default builds retain the ordinary admission
path. This is a Cargo build feature, so feature unification applies.
- Eventloop orchestrates outgoing/incoming packets concurrently and handles the state
- Pings the broker when necessary and detects client side half open connections as well
- Protocol-aware outgoing flow control with configurable in-flight limits
- Queue size based flow control on outgoing packets
- Automatic reconnections by just continuing the `eventloop.poll()/connection.iter()` loop
- Natural backpressure to client APIs during bad network
- Support for `WebSockets`
- Secure transport using TLS
- Unix domain sockets on Unix targets
- Strict MQTT 3.1.1 packet validation on the codec path

In short, everything necessary to maintain a robust connection

Since the eventloop is externally polled (with `iter()/poll()` in a loop)
outside the library and `EventLoop` is accessible, users can
- Distribute incoming messages based on topics
- Stop it when required
- Access internal state for use cases like graceful shutdown or to modify options before reconnection

## Disconnect configuration

Use `disconnect()`, `disconnect_with_timeout(timeout)`, or `disconnect_now()` for
ordinary shutdown. Configured calls use `disconnect_with(DisconnectOptions)` and
`try_disconnect_with(DisconnectOptions)` on both async and blocking clients:

```rust,no_run
use rumqttc::{AsyncClient, ClientError, DisconnectOptions};
use std::time::Duration;

# async fn shutdown(client: &AsyncClient) -> Result<(), ClientError> {
client.disconnect_with(
    DisconnectOptions::graceful_with_timeout(Duration::from_secs(5)),
).await?;
# Ok(())
# }
```

`DisconnectOptions::default()` is graceful; `DisconnectOptions::immediate()` skips
outstanding publish handshakes. Method success confirms admission only.

With the opt-in `ordered-shutdown` feature, `disconnect_after_queued()` and its
configured form `disconnect_after_queued_with(OrderedDisconnectOptions)` return
a separate completion notice. `OrderedDisconnectOptions::new().timeout(duration)`
sets a deadline starting at successful admission. Keep driving the event loop while
waiting for the notice. See the [shutdown recipe](https://github.com/thehouseisonfire/rumqtt/blob/main/docs/recipes/ordered-shutdown.md)
and [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md#disconnect-configuration).

## TCP connection selection

The default connector and `default_socket_connect` use the same shared dialer.
After system hostname resolution completes, it alternates IPv4 and IPv6 addresses,
preserving the resolver's first address family and the order within each family.
It starts attempts 100 ms apart, returns the first successful TCP stream, and drops
all losing attempts before proxy, TLS, WebSocket or MQTT negotiation. Cancelling
the dial future also drops pending attempts.

A fixed nonzero `NetworkOptions::set_bind_addr` port uses sequential resolver order
to avoid overlapping source-port binds. An ephemeral port (`0`) allows racing.
Custom socket connectors own their dialing policy; delegating to
`default_socket_connect` retains the default policy and applies the supplied
network options. The MQTT event loop enforces the overall connection deadline;
standalone helper callers must apply their own timeout.

This provides partial Happy Eyeballs support. It does not implement RFC 8305's
independent A/AAAA resolution or start connecting before system resolution finishes.

## TLS Support

rumqttc supports two TLS backends:

- **`use-rustls`** (default): Uses [rustls](https://github.com/rustls/rustls) with `aws-lc` as the crypto provider and native platform certificates
- **`use-native-tls`**: Uses the platform's native TLS implementation (Secure Transport on macOS, `SChannel` on Windows, OpenSSL on Linux)

### TLS Feature Flags

| Feature | Description |
|---------|-------------|
| `use-rustls` | Enable rustls with `aws-lc` provider (recommended default) |
| `use-rustls-no-provider` | Enable rustls without selecting a crypto provider |
| `use-rustls-aws-lc` | Enable rustls with `aws-lc` provider |
| `use-rustls-ring` | Enable rustls with `ring` provider |
| `use-native-tls` | Enable native-tls backend |

`use-rustls-aws-lc` and `use-rustls-ring` are mutually exclusive. Enabling both results in a compile error.

### Important: Using Both TLS Features

When both `use-rustls-no-provider` and `use-native-tls` features are enabled:

- `TlsConfiguration` does not implement `Default`; this prevents an ambiguous
  backend choice after Cargo feature unification
- Configure TLS explicitly with `MqttOptions::set_transport(Transport::tls_with_config(...))`
- Prefer `MqttOptions::websocket_with_tls_config("client-id", "wss://...", tls_config)` for secure websockets
- For lower-level overrides, `Broker::websocket("ws://...")` plus `MqttOptions::set_transport(Transport::wss_with_config(...))` remains supported

Secure websocket connections upgrade the TCP stream using the selected `TlsConfiguration` before the websocket handshake, so backend selection follows the provided TLS configuration.

In dual-backend dependency graphs, avoid relying on `TlsConfiguration::default()`, because default backend selection must be explicit.
Use `TlsConfiguration::default_rustls()` or `TlsConfiguration::default_native()` (when available) or pass an explicit configuration to
`Transport::tls_with_config(...)` / `Transport::wss_with_config(...)`.

Native-tls WSS can use platform roots via `TlsConfiguration::default_native()` or a custom CA / identity via
`TlsConfiguration::simple_native(...)`.

### WebSocket Broker Targets

Unlike upstream `rumqttc 0.25.x`, selecting `Transport::Ws` or
`Transport::Wss` does not reinterpret a `(host, port)` broker as a WebSocket
URL.
See the [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md#websocket-and-wss)
for complete examples.

### Important notes

- Looping on `connection.iter()`/`eventloop.poll()` is necessary to run the
  event loop and make progress. It yields incoming and outgoing activity
  notifications which allows customization as you see fit.

- Blocking inside the `connection.iter()`/`eventloop.poll()` loop will block
  connection progress.

- Bounded clients apply backpressure through the client request channel. If the
  same task that drives `eventloop.poll()` awaits `publish()`, `subscribe()`,
  `unsubscribe()`, `ack()`, or another request-sending API while that bounded
  channel is full, it can self-block: the request is waiting for the event loop
  to read from the channel, but the event loop cannot make progress until that
  task polls it again. For bounded async clients, prefer driving
  `eventloop.poll()` in a dedicated task and dispatch application work to other
  tasks. When dropping outgoing publishes under overload is intended, use
  `try_publish()` and treat a full-channel error as the drop signal.

- Use `client.disconnect()`/`try_disconnect()` for MQTT-level graceful shutdown.
  Once the event loop processes the barrier from the control-request lane, it
  flushes `QoS` 0 publishes already admitted to protocol processing and drains
  `QoS` 1/ `QoS` 2 publish and tracked subscribe/unsubscribe state already in
  progress (`SUBACK`/`UNSUBACK`), then sends terminal DISCONNECT. Queued but
  unsent flow-controlled publishes are not part of that drain. Use
  `disconnect_with_timeout()` to bound this drain; if the timeout expires first,
  polling returns `ConnectionError::DisconnectTimeout` and DISCONNECT is not
  sent. Use `disconnect_now()` to prioritize DISCONNECT without draining
  unresolved in-flight work. This priority is observed at event-loop scheduling
  points; it does not interrupt connection setup, a write/flush already in
  progress, buffered events, or blocked event-loop polling. Dropping or aborting
  the transport closes locally without sending DISCONNECT and may trigger Will
  publication.

- Builder-created clients route graceful disconnect through the bounded
  control-request lane, so it may pass an earlier flow-controlled publish that
  is not currently sendable. The drain timeout starts only after the event loop
  processes the barrier, not when the client queues it. A successful client call
  confirms channel admission only; cloned clients can still enqueue work before
  they observe terminal shutdown, and that work will not run after the barrier.
  `disconnect_now()` uses a separate priority lane but is not an out-of-band
  transport abort.

- For restart-safe MQTT 3.1.1 persistent sessions, configure
  `MqttOptions::set_session_store(...)` or builder `.session_store(...)`
  together with `clean_session(false)`. rumqttc provides the backend-neutral
  `SessionStore` trait, scoped `SessionStoreKey`, `PersistedSession` data
  model, and canonical `PersistedSession::encode`/`decode` helpers; the
  application owns durable storage layout. Configure
  `set_session_store_scope(...)` when one store is shared across brokers,
  tenants, environments, or connection profiles. The store is saved before tracked
  publish/subscribe/unsubscribe notices report completion when losing the saved
  state would make recovery ambiguous. A save failure is reported through the
  corresponding `SessionPersistence(...)` notice error and
  `ConnectionError::SessionStore`.

- MQTT 3.1.1 `CleanSession = 0` expects both client and server to keep session
  state for reconnect. Without a `SessionStore`, rumqttc can still resume within
  the same live `EventLoop`, but a new process cannot strictly continue a
  broker-retained session unless it restores the local client session state.
  See
  `session-store-file/adapter/examples/persistent_session_file_store_v4.rs`
  for a complete example using the supported file-store adapter.

- Exactly one active `EventLoop` may own and modify a session-store key at a
  time. `SessionStore` does not provide leases, fencing, compare-and-swap, or
  active/passive failover coordination. `save` and `clear` must be atomic: a
  later load must never observe a torn checkpoint, even if cancellation leaves
  completion status indeterminate.

- This crate is intentionally protocol-specific. It does not expose MQTT 5
  features such as AUTH packets, topic aliases, or MQTT 5 property handling.

- On Unix targets, local broker sockets are supported via
  `MqttOptions::new(..., Broker::unix(...))`. When the `url` feature is enabled,
  `MqttOptions::parse_url("unix:///tmp/mqtt.sock?client_id=...")` is also
  supported.

## Protocol compatibility

Session reconciliation is strict by default. For brokers that incorrectly return
Session Present=true on a successful clean-session CONNACK, MQTT 3.1.1 permits
an explicit client decision to continue:

```rust
use rumqttc::{MqttOptions, SessionPresentMismatchPolicy};

let mut options = MqttOptions::new("client", "localhost");
options.protocol_compatibility_mut()
    .set_session_present_mismatch(SessionPresentMismatchPolicy::AcceptAsClean);
```

`AcceptAsClean` treats the accepted connection exactly as fresh: old local
protocol state and replay work are reset, and any checkpoint for the current
scope/client ID must be cleared before connection success. Failed or cancelled
clearing remains pending and is retried before loading a checkpoint.
The broker remains non-conforming; the raw CONNACK still reports Session
Present=true. Use `eventloop.diagnostics().session.connack` to observe raw state,
effective `session_resumed`, and `SessionPresentMismatchAcceptedAsClean`.
Resubscribe whenever the effective session is fresh. This policy applies only
to this successful MQTT 3.1.1 clean-session case, and defaults to `Error`.
