# rumqttc native wrappers

This independent workspace contains the standalone C packet codec and
native client APIs for MQTT 3.1.1 and MQTT 5.

- [`codec-c`](codec-c/README.md) provides the independent C packet codec.
  It depends directly on the MQTT wire codecs and has its own
  [packet and field inventory](codec-c/PARITY.md).
- [`wrapper-core`](wrapper-core/README.md) owns the protocol-neutral native
  client driver and wrapper-facing Rust API.
- [`c`](c/README.md) exposes that API as a versioned C ABI and packages shared
  and static native libraries.
- [`js`](js/README.md) exposes one Node-API JavaScript/TypeScript package for
  Node.js, local Deno, and Bun.
- [`python`](python/README.md) exposes one typed `asyncio` package for CPython
  through a private PyO3 extension.
- [`parity-audit`](parity-audit/README.md) is unpublished repository tooling for
  reviewing declaration coverage and mappings at both native boundaries.

The managed client APIs share a workspace because they adapt wrapper core and
their command, event, completion, and lifecycle contracts must remain coordinated.
The workspace stays in this repository because wrapper core tracks both client
implementations closely.

From the repository root, run:

```bash
cargo test --manifest-path native-wrappers/Cargo.toml --workspace
```

Wrapper-specific build, packaging, and runtime checks are documented in each
crate's README.

The unpublished [parity audit tool](parity-audit/README.md) checks reviewed
native-to-core and core-to-C declarations and mappings across the complete
checkout. Its authoritative ledger generates the decision tables in
[`wrapper-core/PARITY.md`](wrapper-core/PARITY.md). Published crate tests do not
claim repository parity coverage; mapping behavior and C ABI consistency have
separate execution checks.

C manual-ACK callers can transfer event authority into a small owned token and
release publication data before deferred application work finishes. Retained
tokens share single-use authority, retain no client/runtime, and expire on
reconnect. See the [C ownership contract](c/README.md) and
[manual-ACK example](c/examples/manual_acknowledgement.c).

C hosts can independently await the first accepted connection without consuming
application events. Owned first-connection observers support repeatable polling,
bounded blocking waits, and optional host-loop readiness after client destruction.
They record historical success, not current connectivity; keep draining events.
See [first-connection observation](c/README.md#first-connection-observation).

## Session Present compatibility

The MQTT 3.1.1 default rejects a successful clean-session CONNACK with invalid
Session Present=true. The opt-in `AcceptAsClean` policy resolves only this case
as fresh, resets old local protocol state and replay work, and clears the
current scope/client-ID checkpoint before reporting success. Failed or cancelled
clearing remains pending for retry before checkpoint loading. The broker remains
non-conforming and raw connected-event/connection-result flags remain true.

Existing diagnostics expose an optional `connack` observation containing raw
Session Present, effective session resume, and a compatibility reason. Use the
effective session for resubscription decisions. No MQTT 5 clean-start recovery
is introduced; the existing broker-only resume policy retains its restrictions.

Configure `V4Config::session_present_mismatch_policy` with
`SessionPresentMismatchPolicy::{Error, AcceptAsClean}`. `Error` is the default.
`DiagnosticsSnapshot::connack` includes `raw_session_present`, `session_resumed`,
and `ConnAckDiagnostic`. Existing `V5Config::broker_session_resume_policy`
remains flat and maps into the native client's `ProtocolCompatibility`.
The added defaulted Rust fields require updates to exhaustive struct literals;
wrapper-core is private infrastructure and has no stable Rust API promise.

## Custom transports

Wrapper-core and C accept application-owned asynchronous byte streams for both
MQTT versions. Base streams retain native proxy/TLS/WebSocket composition;
established streams supply MQTT-ready bytes with native layering disabled.
Owned buffers, explicit cancellation, bounded retained operations, and fresh
streams on reconnect preserve the managed driver and tracked MQTT operations.
See [wrapper-core](wrapper-core/README.md#custom-transports) and
[the C API](c/README.md#custom-transports) for the contract and runnable example.

C and wrapper-core provide optional `ordered-shutdown` publish fences, disabled
in standard profiles. This adds native successful-admission ordering and tracked
collective completion without changing ordinary graceful close. See the
[C API](c/README.md#ordered-publish-shutdown-optional) and
[measured feature cost](wrapper-core/benches/README.md). Python and JavaScript
continue to expose their existing close policies.

C applications can opt into explicitly owned shared execution for many-client
workloads; dedicated startup remains the default. See the
[C lifecycle contract](c/README.md#shared-execution) and
[execution measurements](wrapper-core/benches/execution.md).

C additionally exposes [bounded deferred command admission](c/README.md#deferred-command-admission)
with owned cancellation-aware observers for publishing, subscriptions, unsubscriptions,
and detached-token ACKs. Admission and MQTT completion remain separate observations;
existing immediate/tracked calls retain their behavior. See the
[independent event-consumer example](c/examples/deferred_admission.c).

## Optional protocol observations

Wrapper-core and C support startup-selected incoming control packets, precise
outgoing packet kinds, and separately selected raw AUTH observations. Selection
defaults off; existing event traffic and terminal ACK results remain unchanged.
Selected events share the bounded application queue, so slow consumers can pause
polling and trigger delivery-timeout termination. Outgoing activity describes
native scheduling, not flush or peer receipt. See the
[availability, selection, and ownership contract](protocol-observations.md).

## Optional host readiness

C hosts can enable optional `readiness` to integrate many clients, MQTT completions,
and deferred admissions into one host event loop using bounded registrations and
an explicitly owned OS wake resource. MQTT keeps managed execution. See the
[C host-loop contract](c/README.md#host-event-loop-readiness-optional).

## Native failure evidence

Wrapper-core and C expose owned scalar native failure classifications, nested
TLS/proxy/WebSocket causes, I/O kinds, target-specific OS codes, packet context,
and size/count evidence. Existing retry/delivery behavior remains authoritative.
See the [mapping, absence and lifetime contract](native-failures.md).

C and wrapper-core optionally provide maintained file-backed session stores with
explicit execution ownership and inactive-key administration. Enable
`file-session-store`; see [the storage and teardown contract](file-session-stores.md).

C applications can optionally reuse [owned immutable publish buffers](c/README.md#owned-immutable-publish-buffers)
through immediate, tracked and deferred admission. Existing view APIs still copy;
final release callbacks, logical accounting and unload lifetimes are explicit.
