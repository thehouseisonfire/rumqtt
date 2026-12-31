# C Wrapper Reconnect Scheduling Commands

Status: complete for wrapper-core and C (Linux x86-64 validation).

## Goal

Let a host pause reconnects during an outage, resume the existing schedule,
or request one attempt when connectivity returns. The
[scheduling commands](../native-wrappers/c/README.md#scheduling-reconnects)
extend both [TODO34 policies](TODO34.md) for MQTT v4 and v5.
[Custom retry decisions](TODO54.md) remain separate.

## Implementation

- [x] Serialize pause-next-attempt, resume, and request-attempt with the start
  of each connection cycle. Define how callers observe acceptance or rejection,
  including concurrent commands and commands received after terminal shutdown.
- [x] Pause gates future cycles. Preserve an attempt already underway and keep
  keepalive, ACK, and AUTH processing active on healthy connections. Any future
  active-attempt cancellation needs a separate transition with native cleanup.
- [x] Resume honors the existing backoff deadline. Request-attempt advances
  one eligible cycle. Specify when it may bypass pause or backoff, whether
  pause persists afterward, and how repeated requests are handled.
- [x] Preserve retry accounting and native session and redirect handling.
  Commands cannot reset or bypass budgets, mandatory terminal decisions,
  shutdown, or absolute deadlines. Keep admission bounded and diagnostics,
  completion observation, and shutdown responsive while paused.
- [x] Use the existing [reconnect wait](../native-wrappers/wrapper-core/src/runtime.rs)
  to gate new cycles. Keep direct Rust polling unchanged and avoid extra
  per-packet work or polling for commands while connected.

## Verification and completion

- [x] Exercise both protocols through wrapper-core and native C callers. Race
  commands against each other, a ready retry timer, and the start of a cycle.
  Verify one requested cycle consumes at most one retry and never grants a
  free retry. Check active attempts and healthy connections remain undisturbed.
- [x] Test bounded admission, immediate and graceful shutdown, and ordered
  deadline cleanup while paused. Verify exhaustion and terminal errors prevent
  further attempts. If TODO54 is present, a request cannot bypass a pending
  decision or reverse a stop.
- [x] Verify a paused client allows peers on a shared worker to progress.
  Compare connected throughput, latency, idle CPU, and per-client memory
  against the existing policy with controls unused and enabled.
- [x] Update the additive C header and exports, usage documentation, parity
  records, and root changelog. Run the C ABI and parity checks.

## Validation

The driver registers for progress before checking the schedule. Command
admission, shutdown admission and cycle start share a lock. A single pending
request skips the wait for one eligible retry and leaves the pause setting
intact. Pause or resume supersedes a request that has yet to start. A pause
holds retries even during ordered shutdown, so resume before an untimed fence
if recovery may be necessary.

- Wrapper-core and C passed their default and ordered-shutdown suites. The
  reconnect policy integration tests passed in 22 feature configurations.
  The TLS connector proof used `OPENSSL_API_COMPAT=30000` with OpenSSL 4.
- Concurrent requests and timer races passed ten repeated runs each on
  dedicated and shared execution. Deferred MQTT 5 reauthentication and
  keepalive completed with retries paused.
- Regression tests cover immediate close after the retry wait consumes its
  wakeup and recovery before the first connection cycle. The driver checks
  committed shutdown before abandoning a session and rejects one-shot requests
  until the initial cycle has started and a retry is waiting.
- Native C reconnect, failure-details and session-recovery fixtures passed.
  C/C++ header, export, package and ABI containment checks passed against the
  pre-change build with four new functions. Static packaging used bundled
  AWS-LC (`AWS_LC_SYS_USE_SYSTEM=0`). The parity audit and strict Clippy passed.

## Connected performance

Linux loopback measurements used the [C execution benchmark](../native-wrappers/wrapper-core/benches/execution.c)
with Mosquitto, 100 shared clients, 1,000 rounds of tracked 64-byte QoS 1
publishes and release builds without default features. The baseline was
`6c8f9dc`. The unused case ran the same consumer against the new library.
The paused case called `rumqttc_client_pause_reconnect` once per connected
client before the ready barrier. The table reports medians of six runs per
case with rotated execution order. Latencies measure publish completion.

| Protocol | Case | Publishes/s | p50 µs | p99 µs | RSS KiB/client |
| --- | --- | ---: | ---: | ---: | ---: |
| v4 | Baseline | 174,552 | 469 | 710 | 135.6 |
| v4 | Unused | 182,408 | 450 | 658 | 136.3 |
| v4 | Paused | 182,614 | 448 | 605 | 135.9 |
| v5 | Baseline | 157,049 | 506 | 693 | 155.2 |
| v5 | Unused | 161,216 | 496 | 745 | 155.4 |
| v5 | Paused | 161,033 | 500 | 722 | 155.5 |

Median idle process CPU measured 0.0% over a 500 ms sample in each case.
RSS divides total process memory by client count and includes shared costs.
Throughput held up across these runs. MQTT 5 p99 was higher in both new
cases. These local measurements cannot establish a general latency bound.
