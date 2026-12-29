# C Wrapper Readiness Notifications for Host Event Loops

Readiness is implemented as an experimental, opt-in feature. Native C consumer,
example, and ABI checks passed on Linux, macOS, and Windows. The
stalled-reactor case passed on Linux, macOS, and Windows. The performance gate
remains open. First-connection observers are covered in
[TODO46](TODO46.md).

Direction: retain experimental opt-in support and perform one bounded pass over
measured administration and host-loop costs. Preserve the original 5% throughput
and 10% p99 gates; a scoped application-specific acceptance contract would be a
separate decision. Do not add spinning policies, notification threads, or scheduler
machinery to match busy polling. If the original gates remain binding and unmet,
defer acceptance instead of expanding this design.

## Goal

Let a C application integrate events and operation observations into its own
reactor without periodic polling or a blocking observer thread per client.

## Foundation and scope

Before readiness, core completion, pending-admission, and connection cells
already retained results and provided asynchronous wakeups. C exposed polling
and timed waits. Receiving from the event and terminal channels consumed those
observations.

Keep MQTT on dedicated or shared managed execution from [TODO33.md](TODO33.md).
Deliver client-event/terminal, MQTT-completion, and [TODO41.md](TODO41.md)
pending-admission readiness first. Include [TODO46.md](TODO46.md) first-connection
observer registrations through
the same immutable-result machinery; basic observer APIs remain independent.
Existing polling and timed-wait APIs remain independently usable.

The initial implementation uses OS wake primitives with no host callbacks,
notification delivery threads, additional runtime, or polling supervisor. It
does not add caller-driven MQTT pumping, callback scheduling, deadlines, or a
replacement Python/JavaScript bridge. The rejected
[explicit Python bridge ADR](../native-wrappers/python/experiments/explicit_python_bridge/ADR.md)
is relevant evidence for keeping scheduling and lifecycle machinery small.

## Implementation requirements

- [x] Add an explicitly owned notification context, shareable across clients and
  operations, with one context usable per host event loop. Keep a constant number
  of OS signaling resources per context, independent of registration count; do
  not allocate a descriptor/handle per source. Define context and registration
  ownership, finite limits, exhaustion errors, and transactional registration.
- [x] Use a bounded registration table with durable ready bits or equivalent
  bounded state. Prefer scanning ready slots over a separate overflowing queue.
  Enforce both per-context registration limits and per-source subscriber limits,
  including subscriptions across contexts, so producer fan-out is bounded.
  Identify registrations with generations so slot reuse cannot misroute stale
  notifications or acknowledgements.
- [x] Define an explicit register/check/arm and drain/acknowledge/rearm protocol
  with durable readiness or source revisions that cannot lose wakeups. Enumerating
  ready sources and draining the OS primitive must not consume source results.
  Acknowledge the observed revision without erasing a newer publication. Returning
  to sleep must either prove no unacknowledged work remains or preserve a wakeup.
  Notifications are hints to inspect authoritative sources; duplicates and
  coalescing are harmless. Registration after readiness must report it immediately.
- [x] Distinguish recurring event readiness from immutable terminal results.
  Event readiness covers queued events and separately published terminal status;
  a partial drain must remain discoverable on rearm. Acknowledged immutable results
  must not repeatedly wake that registration merely because they remain readable.
  New registrations still observe those results. Pending-admission readiness means
  a terminal admission outcome, not a cancellation request or MQTT completion;
  callers register the returned completion separately after admission.
- [x] Instrument event and terminal publication without consuming either channel
  or holding the C event-consumer mutex. Do not implement readiness by running
  `EventConsumer::recv_async()` or a competing receiver. Cover successful event
  enqueue, terminal-only publication, and publication during teardown, including
  driver cancellation before its first poll.
- [x] Choose a portable base contract and explicit platform adapters: a pollable
  descriptor on supported POSIX hosts and a documented waitable Windows object,
  or equivalent supported mechanisms. Report adapter capabilities separately.
  A Windows HANDLE is not a POSIX socket descriptor; document which host wait
  mechanisms each adapter supports rather than promising universal integration.
- [x] Keep producer work bounded and nonblocking, without acquiring host-controlled
  locks or invoking host code on MQTT workers. A saturated OS signal primitive preserves durable
  readiness and must not fail MQTT or block its workers. Define context-local
  failure observation for other signaling errors. Any ready-queue optimization
  must retain a complete bounded-table rescan fallback when saturated.
- [x] Retain only the source observation ownership needed by each registration;
  avoid client/runtime retention and source/context ownership cycles. Retained
  completion, admission, and future connection results stay readable after client
  destruction. Define event-source invalidation and its wakeup on client destruction;
  retention does not authorize use of a destroyed C client or promise retained
  event consumption after destruction.
- [x] A pending-admission registration counts as an external observer under
  TODO41. Releasing the original pending handle keeps observation alive while
  registered. Deregistering the last external owner requests cancellation while
  waiting, using existing arbitration; it does not prove non-admission. Readiness
  acknowledgement and OS-signal draining never request cancellation, and releasing
  a completion registration never cancels admitted MQTT work.
- [x] Support explicit deregistration and context close with an observable
  quiescence boundary proving no future source signal can use retired resources.
  Reject new registrations once closing starts. Define close wakeups, in-flight
  signal arbitration, concurrent waiting/enumeration/rearm, and supported host
  drainer concurrency without relaxing the single event-consumer rule.
  Context-owned borrowed resources stay valid until their documented release
  boundary; hosts must remove them from wait sets before release. Source/client
  destruction must not close a retained context's descriptor/handle. Document
  duplicated-resource ownership and how close prevents late signal/resource reuse.
- [x] Preserve existing event-backpressure termination. A stalled host can still
  terminate its affected client; notification delivery cannot make it a progressing
  MQTT client. Peer clients must continue under shared execution. Readiness neither
  supplies MQTT scheduling nor changes admission or delivery guarantees.
- [x] Add versioned C APIs and capability discovery without changing existing
  record layouts, following [the C ABI policy](../docs/c-abi-compatibility.md).
  Expose borrowed versus duplicated OS resources explicitly and preserve existing
  output initialization and forbidden-blocking-context rules.

## Verification and completion

- [x] Deterministically race readiness publication with registration, checking,
  enumeration, OS draining, acknowledgement, rearming, deregistration, slot reuse,
  and shutdown. Cover already-completed sources, partial event drains, immutable
  results after acknowledgement, full signal buffers, repeated/coalesced wakeups,
  stale acknowledgements, and terminal-only readiness. Prove no competing event
  consumption and no missed publication between checking and sleeping.
- [x] Verify count/fan-out limits, rollback on registration failure, bounded ready
  storage, and any overflow rescan. Test pending-handle release while registered,
  final deregistration racing admission, retained results after client destruction,
  and event-source invalidation without keeping execution alive.
- [x] Exercise multiple clients and completions through native POSIX and Windows
  consumers. The fixture shares one notification context across 12 clients for
  each MQTT version and execution mode.
- [x] Exercise a stalled host reactor through a native C consumer on Linux. Verify
  bounded resources, delivery of ready observations, peer MQTT progress, and the
  stalled client's backpressure termination.
- [x] Run the stalled-reactor case on macOS through CI.
- [x] Run the stalled-reactor case on Windows through CI.
- [x] Verify descriptor/handle ownership, unload safety, late signal rejection,
  concurrent context close/deregistration, and signal quiescence. Run C/C++ header
  and ABI checks. Successful client join alone does not authorize unloading while
  notification resources or host users remain live.
- [ ] Measure the unregistered publication path, active event/completion bursts,
  wake coalescing, host wake latency, and retained memory/OS resources. Compare a
  concrete host-loop workload with polling/blocking observers, including shared
  execution, and record costs and regressions alongside benefits. Set acceptance
  criteria before measurement; reject material MQTT/peer-progress regressions or
  scheduler-like machinery whose measured benefit does not justify its lifecycle cost.
- [x] Document a complete host event-loop example, source/rearm semantics, and
  starvation consequences in the C README and `CHANGELOG.md`; update `PARITY.md`.
  Show registration, waiting, source observation, acknowledgement/rearm, admission
  followed by completion registration, and wait-set removal before teardown.

Complete when the host can sleep until observations may have changed, drain
them safely, and rearm without missed readiness or owning MQTT scheduling, with
bounded signaling resources and demonstrated lifecycle/platform correctness.
Connection-observer readiness completes alongside TODO46 and is recorded separately.

## Implementation evidence and open acceptance items

The core and C implementations provide bounded registrations, revision-based
acknowledgement, non-consuming source observation, and explicit close/quiescence.
The complete [C example](../native-wrappers/c/examples/readiness.c) and
[host protocol](../native-wrappers/c/README.md#host-event-loop-readiness-optional) cover the
observation/rearm and teardown sequences.

Linux passed the core feature matrix, C default/minimal/composed suites, native
consumer and example, C/C++ header and ABI checks, and the three readiness
package-consumer profiles. The macOS and Windows jobs at `a33db31c` also passed
the feature-enabled native consumer, example, and readiness ABI checks.
[Native-wrapper CI](https://github.com/thehouseisonfire/rumqtt/actions/runs/49071795976)

The [stalled-reactor case](../native-wrappers/c/tests/native/native_readiness.c)
passed five consecutive Linux runs for both MQTT versions. The host leaves the
stalled client's one-slot event queue full. The broker waits for a peer QoS 1
PUBLISH before sending the overflow packet. It releases the peer's PUBACK only
after seeing the stalled client acknowledge that packet. The stalled driver
holds an unacknowledged QoS 1 payload until teardown. Its release callback
records when the driver drops that payload, and the test requires the peer's
PUBACK capture to precede the release. After draining the queued
publish, the test rearms and immediately collects the remaining terminal
readiness. A separate check arms a context against the peer's empty event queue
before shutdown and waits for the driver's OS signal. The overflow case also
checks the registration limit, all completion hints, and quiescent teardown.
The existing CI readiness job runs the same consumer on all three platforms.
At `db712f7`, the feature-enabled macOS job passed the consumer and example.
The Windows job at that commit stopped at an MSVC atomic qualifier diagnostic.
At `19ed0a7`, after the release callback was updated to access the atomic
timestamp through its context, Windows passed the feature-enabled native
consumer, example, and readiness ABI checks.
[macOS job](https://github.com/thehouseisonfire/rumqtt/actions/runs/50507496686/job/155844203860)
· [Windows job](https://github.com/thehouseisonfire/rumqtt/actions/runs/50522480724/job/155890695984)

Disposable builds verified that the test catches a blocking send on a full
event queue, missing terminal readiness, and a 1 ms overflow timeout with the
peer's PUBACK delayed by 100 ms. The armed-waiter check also catches a producer
that records terminal readiness without signaling the OS resource.
Both MQTT versions passed with 1.25-second host pauses before and after
submitting the peer probe.

During the original Linux validation, the broader native package suite hit a
`native-auth-invalid` assertion that also reproduced against the pre-change
baseline.

[Measurements and raw datasets](../native-wrappers/wrapper-core/benches/readiness.md)
record two 80-run Linux comparisons. Active readiness replaced roughly 482–493
idle polling waits per 500 ms with one OS wait and added two descriptors per
context without adding threads. The follow-up throughput losses against busy
polling were 40–48% with one client and 5.8–8.2% with 32 clients, exceeding the
predefined 5% gate; p99 evidence is also noisy and crosses the predefined gate
in some cases. Event bursts, hot-peer latency, retained memory, and host wake
latency still need measurement.

The [December 2026 release rerun](../native-wrappers/wrapper-core/benches/readiness.md#linux-release-rerun-2026-12-13)
verified 506,880 QoS 1 completions. The readiness reactor exceeded the 5%
throughput loss limit at both client counts for both protocols. Idle waits fell
from a median of 462–471 timed waits to one OS wait per 500 ms interval.

The bounded follow-up sizes subscriber storage to observed fan-out while preserving
the registration, enumeration, and publication/revision/close protocol. Free-slot
and guarded-batch prototypes were not retained after mixed measurements; no new
public API or context storage was added.
The example bounds dispatch and drains ready work before rearming. The benchmark
keeps the original `active` workload and adds `reactor` and blocking-completion
comparisons, sparse context capacity, simulated host computation, and active CPU
accounting. The original acceptance gates still apply to those open measurements.
