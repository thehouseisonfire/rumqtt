# rumqttc-v5-next

[![crates.io page](https://img.shields.io/crates/v/rumqttc-v5-next.svg)](https://crates.io/crates/rumqttc-v5-next)
[![docs.rs page](https://docs.rs/rumqttc-v5-next/badge.svg)](https://docs.rs/rumqttc-v5-next)

`rumqttc-v5-next` is the explicit MQTT 5 client crate in the rumqtt family.
The `rumqttc-next` package is a facade that re-exports this crate unchanged.

This crate keeps the library target name as `rumqttc` so application code can stay familiar after migrating package names.

Existing upstream `rumqttc` users should see the workspace [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md) for package names,
API changes, and porting recipes.

For production deployment patterns covering TLS, `WebSockets`, proxies,
persistent sessions, reconnect handling, bounded channels, manual ACKs, and
common brokers, see the workspace [recipe guide](https://github.com/thehouseisonfire/rumqtt/blob/main/docs/recipes/README.md).

## Installation

Use the facade package when you want the default MQTT 5 client:

```bash
cargo add rumqttc-next@0.35.0
```

Use this package directly when you want the protocol-scoped crate name:

```bash
cargo add rumqttc-v5-next@0.35.0
```

If the same crate also uses `rumqttc-v4-next`, assign distinct dependency names
because both packages expose a library target named `rumqttc`:

```toml
[dependencies]
rumqttc_v4 = { package = "rumqttc-v4-next", version = "0.35.0" }
rumqttc_v5 = { package = "rumqttc-v5-next", version = "0.35.0" }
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

With a local broker on port 1884, run one example at a time from the workspace root.

```sh
cargo run -p rumqttc-v5-next --example serde_v5
cargo run -p rumqttc-v5-next --example postcard_v5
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
case, and `retain(bool)` supports a runtime choice. MQTT 5 properties can be
added to the same builder:

```rust,ignore
let telemetry = PublishOptions::new(QoS::AtLeastOnce);
let state = PublishOptions::new(QoS::AtLeastOnce).retained();
let dynamic = PublishOptions::new(QoS::AtLeastOnce).retain(is_retained);

client.publish("telemetry/temp", temp, telemetry).await?;
client.publish("state/online", "true", state).await?;
client.publish("dynamic/topic", payload, dynamic).await?;
```

Publish payload validation
--------------------------

Publish APIs validate Topic Names and MQTT 5 property fields before enqueueing.
Payload contents are the application's responsibility by default: when setting
Payload Format Indicator to 1, supply well-formed UTF-8. To reject invalid byte
payloads before admission, enable `PublishOptions::validate_payload(true)`:

```rust,no_run
# use bytes::Bytes;
# use rumqttc::{AsyncClient, ClientError, PublishOptions, PublishProperties};
# async fn publish_text(client: &AsyncClient, payload_bytes: Bytes) -> Result<(), ClientError> {
let checked_text = PublishOptions::at_most_once()
    .properties(PublishProperties {
        payload_format_indicator: Some(1),
        ..Default::default()
    })
    .validate_payload(true);
client.publish("telemetry/text", payload_bytes, checked_text).await?;
# Ok(())
# }
```

Checked publishes scan arbitrary bytes only when the payload is marked as UTF-8.
`String` and `&str` inputs already guarantee UTF-8 and skip this scan. Existing
`IntoPublishPayload` implementations remain supported; implementations with an
existing validity guarantee can override `is_utf8_validated` to reuse it.
This option is independent of negotiated-capability admission. Metadata checks,
including NUL rejection in property strings, remain enabled in both modes.

Negotiated publish admission
----------------------------

Builders default to `PublishAdmissionPolicy::EventLoopValidated`, which keeps
the usual ability to queue work while disconnected. Native wrappers and other
producers that need pre-queue capability checks can select
`RequireNegotiatedCapabilities`. In that mode, alias-free, non-retained `QoS` 0
is admissible before CONNACK; `QoS` 1/2, retained, and Topic Alias publishes
return `ClientError::PublishAdmissionPending` with a waiter until capabilities
are known. Negotiated rejections use `PublishAdmissionRejected`, and Topic Alias
mapping changes occur only after successful request-channel admission.
If you replace the session store and call `reset_session_state()` while
connected, the current broker limits still apply. Aliases established on
the connection remain available. Aliases queued only in discarded requests
are unavailable.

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
`unsubscribe_tracked(...).wait_async()` returns `UnsubAck`. MQTT 5 broker ACKs
are returned as `Ok(...)` even when their reason code reports failure or
rejection, so applications can inspect reason codes and properties. Use
`wait_completion_async()` when only completion/failure status is needed.

See `examples/tracked_notices_v5.rs` for a runnable async example.

On the synchronous `Client`, `publish_tracked()` waits for queue capacity and
any configured publish budget. `try_publish_tracked()` returns backpressure
immediately. Both return a `PublishNotice` on admission or a `ClientError` if
admission fails. This includes `PublishAdmissionPending` when the selected
policy requires capabilities that are still unavailable. Dropping the notice
leaves the publish active. Drive `Connection::iter()` on another thread while
waiting for admission or completion. Successful completion means local transport
flush for `QoS` 0, `PUBACK` for `QoS` 1, and `PUBCOMP` for `QoS` 2 under the tracked
recovery rules. Both wait methods return `PublishNoticeError` if the operation
fails before a protocol result. Use `notice.wait()` to inspect the broker's ACK
details or `notice.wait_completion()` to turn broker rejections into errors.
See [the synchronous example](examples/sync_tracked_publish_v5.rs).

Resubscribing after reconnect
------------------------------

The event loop yields `Event::Incoming(Packet::ConnAck(_))` after every
successful connection, including automatic reconnects. If `session_present` is
false, the broker has a fresh session and no longer has the client's
subscriptions. Keep the desired subscription set in the application and reissue
it on those `CONNACK`s.

See `examples/resubscribe_on_reconnect_v5.rs` for a runnable async example.

Structured lifecycle tracing
----------------------------

Enable the `tracing` feature to emit low-frequency structured lifecycle events
under the `rumqttc::lifecycle` target. The crate emits events for connection
attempts, failed attempts, established and lost connections, restored sessions,
prepared replay state, and typed MQTT protocol violations. It does not install a
subscriber; applications remain responsible for choosing and configuring one.

```toml
[dependencies]
rumqttc-v5-next = { version = "0.35.0", features = ["tracing"] }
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
- MQTT 5 properties, reason codes, session controls, and topic aliases
- Enable `auth-scram` to build the `async_auth_scram` and `sync_auth_scram`
  examples, which implement enhanced authentication with `scram-rs`.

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

MQTT 5 adds independent `.reason(reason)` and `.properties(properties)` setters.
The former properties-specific disconnect methods are replaced by these configured
calls; the normal reason and absent properties remain the defaults.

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

Rustls is the built-in TLS backend. The default `use-rustls` feature selects
AWS-LC and uses system CA certificates with `WebPKI` for verification.

| Feature | Description |
|---------|-------------|
| `use-rustls` | Enable Rustls with AWS-LC by default |
| `use-rustls-no-provider` | Enable Rustls with an application-selected crypto provider |
| `use-rustls-aws-lc` | Enable Rustls with AWS-LC |
| `use-rustls-ring` | Enable Rustls with ring |
| `use-rustls-graviola` | Enable Rustls with Graviola on supported `x86_64` and `aarch64` CPUs |
| `rustls-platform-verifier` | Enable opt-in OS certificate verification with Rustls |
| `custom-tls` | Enable application-supplied TLS connectors, including builds without Rustls |

The AWS-LC, ring, and Graviola provider features are mutually exclusive. Set
`default-features = false` to select ring or Graviola.
Use `TlsConfiguration::try_rustls_with_platform_verifier(...)` to select OS
certificate verification explicitly. For a custom TLS engine, implement
`TlsHandshakeConnector` and pass `TlsConfiguration::Connector` to
`Transport::tls_with_config(...)` or `MqttOptions::websocket_with_tls_config(...)`.
The WebSocket handshake runs after the selected TLS handshake.

See the [TLS recipes](../docs/recipes/tls.md) for trust policies and client
certificate configuration.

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

- With `clean_start(false)`, rumqttc keeps MQTT session state in memory across
  automatic reconnects made by the same `EventLoop`. This lets a transient
  network reconnect resume in-flight `QoS` 1/2 packets and pending operations when
  the broker returns `Session Present = 1`. A new process or newly constructed
  `EventLoop` does not have that local state; in strict MQTT 5 mode, rumqttc
  rejects `Session Present = 1` in that case with
  `ConnectionError::SessionStateMismatch`.

- To resume local MQTT session state across newly constructed clients or process
  restarts, configure `MqttOptions::set_session_store(...)` or builder
  `.session_store(...)` together with `clean_start(false)`. rumqttc provides the
  backend-neutral `SessionStore` trait, scoped `SessionStoreKey`,
  `PersistedSession` data model, and canonical `PersistedSession::encode`/
  `decode` helpers; the application supplies the storage backend and layout. No
  file or database adapter is built into the client crate. Configure
  `set_session_store_scope(...)` when one store is shared across brokers,
  tenants, environments, or connection profiles. Store implementations should
  make `save(...)` and `clear(...)` atomic. Tracked publish, subscribe, and unsubscribe
  notices are completed only after the updated session checkpoint is saved; a
  save failure is reported through the corresponding `SessionPersistence(...)`
  notice error. rumqttc clears the configured store when the broker starts a
  fresh session (`Session Present = 0`), when local session state is explicitly
  reset, or when the effective session expiry is zero at disconnect. See
  `session-store-file/adapter/examples/persistent_session_file_store_v5.rs`
  for a complete example using the supported file-store adapter.

- The event loop associates pending work with the Client Identifier, store
  scope, and store instance. After cancelling `poll()` during CONNECT, retrying
  with the same identity preserves pending work **when the broker resumes the
  session**. If the broker starts a fresh session (`Session Present = 0`),
  requests still in the client channels remain queued. Calling `clean()` moves
  those requests into the pending queue, which a fresh session discards.
  Tracked publishes moved by `clean()` then receive `PublishNoticeError::SessionReset`.

  Changing any part of the identity before reconnecting discards the previous session's
  pending work, including requests still in the client channels. The event loop
  releases their publish budget before loading the replacement checkpoint.
  Tracked publishes receive `PublishNoticeError::SessionReset`.
  Clone the existing options or reuse the same `Arc` with `set_session_store_arc`
  to keep the store identity when reconfiguring the client.

- For restart-safe local session resume, configure a `SessionStore`.
  MQTT-3.2.2-4 requires a client that lacks Session State to close a connection
  that returns `Session Present = 1`; MQTT-3.1.2-23 requires Client and Server
  Session State to be stored after a connection closes when the Session Expiry
  Interval is greater than zero. Without a `SessionStore`, rumqttc can still be
  strict by rejecting broker-only resume after a new process or newly constructed
  `EventLoop`, but it cannot strictly continue that resumed session because the
  local client state was not restored. The configured store's conservative
  PUBLISH recovery representation has a narrowly scoped first-transmission DUP
  qualification documented in
  [`docs/design.md`](../docs/design.md#persistent-recovery-and-the-dup-flag).

- Exactly one active `EventLoop` may own and modify a session-store key at a
  time. `SessionStore` does not provide leases, fencing, compare-and-swap, or
  active/passive failover coordination. A later load must never observe a torn
  checkpoint, even if cancellation leaves `save` or `clear` completion status
  indeterminate.

- An invalid persisted `QoS` 2 PUBLISH can still have an outstanding exchange at
  the broker. If CONNACK reports `Session Present = 1`, the client closes the
  connection and returns `ConnectionError::SessionRestore` with
  `SessionRestoreError::UnreplayableQoS2Publish { pkid }`. With nonzero expiry,
  the checkpoint stays intact, including other pending work. This also applies
  with `AllowBrokerOnly`.
  A fresh session (`Session Present = 0`) clears the old checkpoint. To explicitly
  abandon the old session, reconnect with Clean Start enabled. Resetting only
  the local state cannot release identifiers held by the broker.

- If the broker lowers `Maximum QoS` or disables retained publishes and this
  prevents `QoS` 2 replay, the client rejects the resumed connection. Nonzero
  expiry keeps the exchange available for a later compatible connection.

- If the broker resumes a session with zero expiry, closing the connection
  ends that session. This includes failure or cancellation while saving the
  checkpoint, validating replay or verifying authentication after CONNACK.
  The client discards expired replay and clears the corresponding checkpoint.
  Keep polling to finish asynchronous cleanup, even after a redirect rolls
  back to a different store.

- If session reconciliation fails after CONNACK, the client calls the active
  authenticator's `failure` callback once and queues an authentication failure
  with `AuthFailureReason::ConnectionClosed`. The call to `poll()` returns the
  original session error.

- When recovery filters invalid `QoS` 1 publishes or subscription requests,
  the client checks replay limits and reserves the publish budget before CONNECT.
  A fresh session clears the old checkpoint without saving a replacement.
  If a fresh session or an identity change discards publishes that survived
  filtering, an ordered shutdown requested during CONNECT fails with
  `DisconnectNoticeError::SessionReset`. In that case a fresh CONNACK can
  still be delivered, but the transport is closed. Shutdown also fails if a retry after
  cancellation loses a previously observed exchange, even with `AllowBrokerOnly`.
  Reusing a packet identifier for a different publish cannot satisfy the
  original request. A `QoS` 2 PUBLISH can progress to PUBREL on the same identifier.
  If shutdown is requested after the loss, the notice reports
  `DisconnectNoticeError::Publish(PublishNoticeError::SessionReset)`.
  A checkpoint that had no surviving publishes from the start does not
  prevent ordered shutdown.
  On a resumed session, the client saves the filtered checkpoint with the
  negotiated session expiry before queuing replay. Restored requests precede
  work queued during CONNECT, including ordered shutdown after a cancelled
  `poll()` and `clean()`. A failed save closes the connection and releases
  the reservations. With nonzero expiry the next attempt can reload. With
  zero expiry the client must clear the checkpoint before reuse. If the save
  fails or times out during ordered shutdown, keep polling until `RequestsDone`
  to finish any asynchronous clear. A clear failure is reported separately
  after a failed save.
  With `owned-session-store`, worker-backed stores can override
  `SessionStore::save_shared` to serialize the checkpoint off-thread. Releasing
  the shared snapshot before returning lets the client reuse its buffers.

- On return from a failed redirect, the client releases the target's
  provisional reservations before restoring the original session. Bounded
  publish admission stays closed while the origin checkpoint reloads.
  If a mandatory clear fails, the client retries it before loading the same
  store, scope, and Client Identifier again. Reuse the same `Arc` when
  supplying a store through `RedirectTargetProfile::session_store_arc` so
  the client can recognize that store on later attempts.

- Applications that intentionally rely on broker-retained messages after local
  state loss can opt into non-strict MQTT 5 compatibility mode with
  `options.protocol_compatibility_mut().set_broker_session_resume_policy(BrokerSessionResumePolicy::AllowBrokerOnly)`.
  The existing `MqttOptions` getter/setter and builder entry points remain
  forwarding APIs to that same policy; no deprecation is introduced.
  This accepts broker-only session reuse for a stable `ClientID`, but the client
  cannot reconcile `QoS` 1/2 packets or other in-flight operations that were lost
  with the previous process or `EventLoop`. The client skips checkpoint saves
  while operating in broker-only mode.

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

- This crate is MQTT 5-specific. If you need MQTT 3.1.1 instead, use
  `rumqttc-v4-next`.

- On Unix targets, local broker sockets are supported via
  `MqttOptions::new(..., Broker::unix(...))`. When the `url` feature is enabled,
  `MqttOptions::parse_url("unix:///tmp/mqtt.sock")` is also supported.
  You can set the client ID after parsing with `set_client_id`.

## Broker redirects

MQTT 5 brokers can return `Use Another Server` or `Server Moved` in CONNACK or
DISCONNECT together with a Server Reference. rumqttc never changes endpoints
silently: without a configured `RedirectPolicy`, polling returns a structured
`ConnectionError::Redirect` containing the reason, reference, source packet,
and `RedirectFailure::Disabled`.

Automatic following is opt-in and bounded:

```rust
use std::num::NonZeroUsize;
use rumqttc::{
    MqttOptions, RedirectDecision, RedirectPolicy, RedirectTargetError,
    RedirectTargetProfile, SrvLookupError, SrvRecord, SrvResolver, Transport,
};

let policy = RedirectPolicy::try_new(NonZeroUsize::new(3).unwrap(), |context| {
    let reference = context.references.first().cloned()
        .ok_or(RedirectTargetError::NoTarget)?;
    let profile = RedirectTargetProfile::isolated(reference, Transport::tcp())?;
    Ok(RedirectDecision::follow(profile))
});
let mut options = MqttOptions::builder("client", "primary.example")
    .redirect_policy(policy)
    .build();

// Optional: inject controlled DNS instead of the lazy host-system resolver.
options.set_srv_resolver(SrvResolver::new(|owner| async move {
    assert_eq!(owner, "_mqtt._tcp.cluster.example.com.");
    Ok::<_, SrvLookupError>(vec![SrvRecord {
        priority: 10,
        weight: 20,
        port: 8883,
        target: "broker-2.example.net.".into(),
    }])
}));
```

Enable the optional `async-redirect` Cargo feature to use `RedirectPolicy::new_async`.
The default build omits the deferred policy and its shutdown notifier.
This example passes each request to a separate task over a bounded channel.
The task receives an `OwnedRedirectContext` and a single reply sender.

```rust
# #[cfg(feature = "async-redirect")]
# {
use rumqttc::{OwnedRedirectContext, RedirectPolicy, RedirectPolicyFailure, RedirectPolicyResult};
use std::{num::NonZeroUsize, time::Duration};
use tokio::sync::{mpsc, oneshot};

type Approval = (OwnedRedirectContext, oneshot::Sender<RedirectPolicyResult>);
let (tx, mut requests) = mpsc::channel::<Approval>(4);
let policy = RedirectPolicy::new_async(
    NonZeroUsize::new(3).unwrap(),
    Duration::from_secs(5),
    move |request| {
        let tx = tx.clone();
        async move {
            let (reply, answer) = oneshot::channel();
            tx.send((request, reply)).await.map_err(|_| RedirectPolicyFailure::Callback)?;
            answer.await.map_err(|_| RedirectPolicyFailure::Callback)?
        }
    },
).unwrap();
// Install the policy with options.set_redirect_policy(policy).
// A separate task reads requests and replies with a decision for that request.
# }
```

Each decision gets a fresh absolute deadline covering the callback and profile
preparation. Keep driving `EventLoop::poll` while the application decides.
The future runs on the polling task, so its constructor, polls and destructor
must return promptly. Timeout, admitted shutdown and dropping the enclosing
poll cancel the future. A worker can check `reply.is_closed()` and must tolerate
a failed send. Dropping a poll during approval never restarts the decision.
The next poll honors admitted shutdown or session recovery. Shutdown rolls
back an unestablished target, while recovery keeps its pinned route and
identity. Without either request, the next poll reports
`RedirectPolicyFailure::Callback` through the redirect error. SRV lookups and
connection attempts retain their own timeouts.

With panic unwinding enabled, a panic while creating, polling or completing
the decision future produces `RedirectPolicyFailure::Panic`. If the future's
destructor panics during cancellation, the event loop preserves the original
timeout, shutdown, recovery or poll cancellation outcome.

An accepted decision yields `Event::Redirect` before the next `poll()` attempts
the advertised target. Server References accept the MQTT authority forms
`host`, `host:port`, and bracketed IPv6, plus absolute `mqtt`, `mqtts`, `ws`,
and `wss` URIs. URI schemes constrain the selected transport; secure schemes
require an explicitly supplied TLS configuration. `ws` and `wss` paths and
queries are preserved verbatim as the WebSocket request target. User
information, fragments, invalid ports, and TCP-MQTT URI paths or queries are
rejected. Authority references matching `_service._tcp.non-empty-domain` use
DNS SRV; the service label is broker-selected and an explicit authority port is
rejected because each SRV record supplies its own port. `_udp` and incomplete
SRV-shaped names remain ordinary authorities.

After policy approval, SRV lookup begins on the poll after `Event::Redirect`.
The complete answer is validated, bounded to 32 usable targets, and ordered by
RFC 2782 priority and weight. Only socket, proxy, TLS, or other target-transport
establishment failures advance to the next candidate; a CONNACK, MQTT
authentication, protocol, or session error does not. Lookup errors and exhausted
answers never fall back to the underscored owner or a default MQTT port.

The selected SRV target and port are passed unchanged to custom socket
connectors and proxies. For TLS redirects, the selected target hostname—not the
underscored SRV owner or an eagerly resolved address—is used for SNI and DNS-ID
certificate verification. This is routing behavior only; it does not implement
SRV-ID, DANE/TLSA, or DNSSEC authentication and does not authorize credentials.

The development version offers an opt-in `system-srv-resolver` feature for
lazy, cached lookup through Hickory using the host DNS configuration.

The SRV types and custom resolver API remain available without Hickory. An
explicitly configured `SrvResolver` always takes precedence. Clearing it restores
system resolution when the feature is enabled, or the `Unavailable` mode otherwise.
In the latter mode, approving an SRV reference still yields `Event::Redirect`, and
the following poll returns `RedirectFailure::SrvResolverUnavailable` without
attempting a connection. Use `MqttOptions::srv_resolver_mode()` to inspect the
effective mode.

`RedirectReference::ensure_supported()` lets policy inspect feature
availability before selection. Builds without WebSocket or TLS support still
parse those URI schemes, while attempted materialization reports
`WebsocketUnavailable` or `TlsUnavailable`. `RedirectPolicy::new` remains the
infallible convenience API; use `try_new` when constructing profiles so target
errors remain structured.

`RedirectTargetProfile::isolated` is the security default. It clears CONNECT
and enhanced authentication, proxy configuration, and websocket request
modifiers; requests a fresh server-assigned Client Identifier; starts a clean
zero-expiry session; disables the old session store; and fails pending tracked
operations with their `Redirected` notice error. Supplying a TLS transport can
explicitly reuse TLS client credentials. Authentication, Client Identifier,
network credential hooks, and session scope have separate opt-in profile
methods. URI queries are opaque WebSocket routing data and never configure
MQTT, TLS, proxy, or HTTP credentials. An isolated redirect leaves the old
endpoint's checkpoint untouched.

`RedirectTargetProfile::broker()` returns `Some` for directly materialized
authority/URI targets and `None` while an SRV target awaits resolution.

`Use Another Server` applies to the redirected connection only and restores the
previous endpoint after it ends. A successfully connected `Server Moved` target
becomes the event loop's endpoint for its remaining lifetime. Redirect loops,
unadvertised targets, policy rejection, attempt exhaustion, and target
connection failures remain structured redirect errors; a failed target retains
the broker's original redirect outcome and does not commit the new endpoint.
If graceful or immediate client shutdown is already queued, shutdown takes
precedence and no redirect policy or target transition is applied.

A redirect profile can allow session reuse. Each successful CONNACK must also
confirm resumption of the local session for its pending work to follow the
client back to the origin. A redirect during CONNECT leaves that decision to
the next target. Changing the client ID, store scope, or store instance breaks
that continuity. On rollback the client reloads the origin's own checkpoint.

When a temporary target starts a fresh session under the origin's client ID
and store scope, the client clears the shared checkpoint and keeps the
target's work in memory only. Use a separate store scope for a temporary
target that needs its own durable checkpoint. If the origin later reports
Session Present without matching local state, the default strict policy
returns `SessionStateMismatch`. A successful `Server Moved` commits the
target as the new endpoint and permits normal checkpointing.

Ordered shutdown still covers origin publishes held for redirect rollback.
If the target fails and the origin resumes, those exchanges can finish on
the origin. A redirect before session acceptance leaves the durable checkpoint
available for reload even if CONNECT omitted expiry or requested zero.
A permanent move or shutdown on an isolated target that leaves
them unfinished reports `Publish(Redirected)`. Individual tracked operations
still receive their `Redirected` notices when the sessions separate.

## Protocol compatibility and session observations

`ProtocolCompatibility` owns the deliberate `BrokerSessionResumePolicy`
exception, defaulting to `Strict`. Ordinary topic-alias, redirect, acknowledgement,
and transport configuration remains independent. MQTT 3.1.1's `AcceptAsClean`
policy is unavailable here; Clean Start with Session Present=true is rejected
under every broker-session policy.

`eventloop.diagnostics().session.connack` separates raw broker Session Present
from effective `session_resumed` and reports `BrokerOnlySessionResume` when that
explicit compatibility policy was used. It is committed only after all
connection-establishment barriers succeed and is cleared on connection cleanup.
Raw CONNACK packets remain unchanged.

The default-off `bounded-publish` Cargo feature enables retained publish budgets
and detailed terminal transmission outcomes. Without it, Rust clients retain compact
request and completion storage. Strict negotiated-capability admission and ordinary
tracked publish notices remain available without this feature.

The development versions of `rumqttc-v5-next` and the `rumqttc-next`
facade expose this feature.

With the feature enabled, builder
`publish_budget(PublishBudgetLimits { max_outstanding, max_bytes })` opts into
finite retained publish accounting across channel, replay and protocol state,
including restored PUBLISH/PUBREL. Both values must be nonzero; invalid limits
return `ClientBuildError::Config(ConfigError::InvalidPublishBudget)`.
Clients remain unbudgeted unless limits are configured. `publish_budget_snapshot()`
observes current usage. `PublishNotice::wait_outcome[_async]` additionally reports
conservative transmission history, while existing notice methods keep their result API.

Callers using budget or outcome APIs introduced before this feature must now enable
`bounded-publish`. Native wrappers enable it automatically and retain their configured
budgets. Cargo unifies dependency features, so an application using both wrappers and
direct Rust clients also compiles the direct clients with this feature. Budget enforcement
still requires per-client configuration. The
[wrapper accounting contract](../native-wrappers/wrapper-core/publish-admission.md)
describes byte charges, recovery and capacity reclamation.
