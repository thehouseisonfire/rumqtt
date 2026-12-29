# Manual ACK Recipes

Manual ACK mode lets the application decide when incoming QoS 1 and QoS 2
publishes are acknowledged.

Compile-checked examples:

- v4: `rumqttc-v4/examples/async_manual_acks.rs`
- v5: `rumqttc-v5/examples/async_manual_acks_v5.rs`

## Basic Pattern

Configure manual ACK mode before building the client:

```rust,no_run
use rumqttc::{AckMode, MqttOptions};

let mut options = MqttOptions::new("client-id", ("localhost", 1883));
options.set_ack_mode(AckMode::Manual);
```

When a publish arrives, prepare the matching ACK and send it after application
processing succeeds:

```rust,no_run
# use rumqttc::{AsyncClient, Publish};
# async fn ack_publish(client: AsyncClient, publish: Publish) {
if let Some(ack) = client.prepare_delivery_ack(&publish) {
    client.ack_delivery(ack).await.expect("ACK should be queued");
}
# }
```

## Deadlock Avoidance

Do not block the event loop while waiting for work that itself needs the event
loop to make progress. For bounded clients, send manual ACKs from another task
or make sure the event loop continues polling.

## Deferring an acknowledgement

Call `prepare_delivery_ack(&publish)` on the received PUBLISH or a clone.
Keep the returned `DeliveryAck`
and submit it with `ack_delivery` or `try_ack_delivery`. The handle can outlive
the PUBLISH. In MQTT 5, use `packet_mut()` on the handle to set a reason code
or properties while keeping the packet identifier and acknowledgement kind.
Retries of an outstanding delivery share its identity. Editing the topic or
payload preserves that identity. Leave `pkid`, `qos` and `delivery_id` intact.

An ordinary disconnect discards queued manual ACKs. When the broker resumes
the session and retransmits an outstanding QoS 2 PUBLISH, you can submit the
ACK again using the original PUBLISH or its prepared handle. Starting a fresh
session or loading a stored checkpoint invalidates earlier local handles.

After an isolated MQTT 5 redirect rolls back, the original broker can resume
the session directly or redirect the client to a target approved for session
reuse. In either case the broker must confirm resumption before you can reuse
pending QoS 2 delivery handles. If a temporary target starts a fresh session,
its handles stay with that session. They cannot acknowledge a delivery at
the origin, even if the broker uses the same packet identifier.

## Who drives the QoS 2 handshake

If an `EventLoop` manages the connection, submit your `DeliveryAck` through
`ack_delivery` or `try_ack_delivery`. After a redirect rolls back, wait for
session resumption and redelivery before resubmitting. The event loop sends
PUBREC and handles the broker's PUBREL.

If you drive MQTT packets yourself, send the packet returned by
`MqttState::handle_outgoing_packet` and pass subsequent packets to that same
state. Only the state that produced a successful PUBREC expects PUBREL.
Sending a clone's PUBREC on the event loop's connection can leave the event
loop unable to recognize the broker's PUBREL.

An explicit PUBACK or PUBREC retires its delivery handle across copies,
including an origin session saved during an MQTT 5 redirect. This prevents
duplicate acknowledgements. It does not transfer the handshake to another
copy. Automatic replies and cleanup on a clone affect only that clone.
If another copy has already completed the ACK and you receive a retry
through `MqttState::handle_incoming_packet`, use the new PUBLISH's handle.

If you receive a manual-ACK PUBLISH through a standalone `MqttState` and
then install that state in the event loop, you can queue its ACK before the
next poll. Use the original PUBLISH or its prepared delivery handle.

## Raw acknowledgements

`ack(&publish)` and `try_ack(&publish)` use the delivery ID on a received
PUBLISH. A manually constructed packet with no ID uses the raw ACK path.
`prepare_ack` builds a raw MQTT acknowledgement packet,
which binds by packet ID in the event loop's adopted state when submitted
through `manual_ack` or `try_manual_ack`. After replacing `EventLoop::state`
or calling `MqttState::handle_incoming_packet` directly, let the event loop
poll the state before submitting a raw ACK. If you need to acknowledge sooner,
use the received PUBLISH or a `DeliveryAck`.

Successful queueing confirms admission to the request channel. The event loop
discards raw ACKs that had no matching delivery at submission or whose delivery
has since changed. A later snapshot cannot supply a missing match.

## MQTT 5 Reason Codes

For an accepted publication, use the default `Success` (`0x00`) for PUBACK or
PUBREC. Only the server can send `NoMatchingSubscribers` (`0x10`). A Reason
String and User Properties can give the broker additional diagnostics. The
original publisher does not receive them as an application response.

A negative PUBACK or PUBREC ends that delivery. Even during temporary overload,
`QuotaExceeded` does not request redelivery. For a shared subscription, the
broker must discard the message and cannot reassign it to another subscriber.
