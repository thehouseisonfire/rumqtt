# C Wrapper Asynchronous Retry Decisions

Status: complete.

## Goal

Allow an application to decide whether and when to retry an eligible failure
in MQTT v4 or v5. Keep the callback independent of the
[scheduling commands](TODO53.md) and preserve native ownership of MQTT recovery.

## Use case

During a broker outage, clients across multiple processes must obtain a retry
slot from a shared rate limiter. The service uses the broker refusal or I/O
failure and attempt count to grant a slot, defer it, or stop retries. A local
backoff cannot account for other processes. Reacting to a disconnect event
with a pause races a ready retry, especially with zero backoff. Even a
one-shot request must respect the shared admission decision.

## Implementation

- [x] Before adding a public callback, document a use case that the classified
  policy and scheduling commands cannot reasonably address.
- [x] Add opt-in, owned asynchronous decision registration in wrapper-core
  and C. Provide typed, sanitized failure context and attempt information.
  Document reentrancy and require prompt callback return so shared runtime
  workers remain available.
- [x] Allow stop, delay, or retry only for eligible failures. Preserve mandatory
  terminal errors, retry budgets, absolute deadlines, shutdown, and native
  session and redirect reconciliation. Recheck eligibility before starting a
  cycle. If TODO53 is present, define how a decision interacts with a pause,
  a requested attempt, and the existing backoff deadline.
- [x] Bound decision time and define timeout, abandonment, and cancellation
  outcomes explicitly. Never fall back to implicit unlimited retries. Reject
  stale or duplicate responses and release the callback owner exactly once.
- [x] Keep direct Rust polling unchanged. Confine decision processing to
  eligible failures and avoid per-packet work or callback allocations for
  clients without a registration.

## Verification and completion

- [x] Exercise stop, delay, and retry through wrapper-core and native C callers
  for both protocols. Verify sanitized context, attempt counts, and enforcement
  of terminal limits even when a response races shutdown or deadline expiry.
- [x] Test timeout, abandonment, cancellation, stale, duplicate, and reentrant
  responses, including responses after client destruction. Verify exactly-once
  owner release on every exit path.
- [x] Verify other clients on a shared worker keep progressing while decisions
  are pending. Measure concurrent reconnects and compare connected throughput,
  latency, idle CPU, and per-client memory with and without registration.
- [x] Update the additive C header and exports, callback ownership documentation,
  parity records, and root changelog. Run the C ABI and parity checks.

## Implementation notes

The [C contract](../native-wrappers/c/README.md#asynchronous-retry-decisions)
and [wrapper-core contract](../native-wrappers/wrapper-core/README.md#asynchronous-retry-decisions)
describe registration, reentrancy, ownership and shutdown. Approval keeps
the original schedule. A host delay adds a minimum measured from the reply.
A one-shot request skips ordinary backoff and pause only. Stop, timeout and
abandonment have distinct terminal codes. The driver keeps the underlying
failure in reconnect diagnostics.

[Wrapper-core tests](../native-wrappers/wrapper-core/tests/reconnect_policy.rs)
exercise both versions, including pending operations, session clearing,
reentrant scheduling, moved responders and rejected publishes whose payload
owners explicitly complete or drop a responder during admission. Tests with
paused and advanced caller runtimes check that replies, abandonment and
minimum delays use the driver's monotonic time base.
The [ordered shutdown tests](../native-wrappers/wrapper-core/tests/ordered_shutdown.rs)
gate terminal checkpoint writes to verify that replies stay invalid after
the fence resolves. A regression in `handle.rs` checks responses after
committed immediate shutdown or explicit deadline expiry before the driver
wakes. The [native C fixture](../native-wrappers/c/tests/native/native_reconnect.c)
covers callback ownership, inline and deferred completion, stale handles,
exhaustion and terminal refusal. The additive ABI check includes comparison
against the pre-change header and library at `6bb24ca`.

Linux verification passed the wrapper-core and C suites with default features
and ordered shutdown, the reconnect policy suite across 23 Cargo feature
configurations and the shared-execution run with ordered shutdown. Formatting,
strict Clippy, native C reconnect, failure and recovery tests, optional error
outputs, the C ABI suite and the parity audit passed.

## Local performance

Linux loopback measurements used the [C execution benchmark](../native-wrappers/wrapper-core/benches/execution.c)
with 100 clients on one shared execution context. Release builds disabled
default features. Each client used classified retries with fixed 20 ms
backoff and no jitter. The baseline was `6bb24ca`. The registered case used
an inline ALLOW reply. Measurements below are medians of 12 runs per case
with rotated execution order.

Connected traffic used Mosquitto and 600 rounds of 64-byte tracked QoS 1
publishes per client. Latencies measure completion. Idle CPU was sampled for
500 ms at the ready barrier. RSS includes shared process costs divided by
the client count. For the reconnect run a local TCP fixture accepted all 100
connections, closed them together at the ready barrier and immediately
accepted new connections. Time includes backoff and runs through observation
of the last successful reconnect.

| Protocol | Build | Publishes/s | p50 µs | p99 µs | RSS KiB/client | Idle CPU | Reconnect all ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| v4 | Baseline | 161,458 | 490 | 895 | 136.38 | 0.0% | 23.62 |
| v4 | Unregistered | 163,357 | 484 | 894 | 136.92 | 0.0% | 23.89 |
| v4 | Registered | 160,093 | 483 | 871 | 137.22 | 0.0% | 23.87 |
| v5 | Baseline | 144,670 | 526 | 1,140 | 156.04 | 0.0% | 24.26 |
| v5 | Unregistered | 150,140 | 523 | 890 | 156.20 | 0.0% | 24.17 |
| v5 | Registered | 146,786 | 527 | 884 | 156.32 | 0.0% | 23.50 |

Run-to-run variation exceeded the median throughput difference between the
registered and unregistered cases. A shorter preliminary MQTT 5 run also
reversed the ordering against baseline. These local samples cannot establish
a latency bound. For an automatic retry, the earliest start is the later of
the original backoff deadline and the reply time plus any host delay.
