# Experimental transport write timeout

**Deferred. This branch preserves a benchmark prototype for future review and
is not ready to merge.** Start with the [complete benchmark matrix](results.md)
or the [reproduction guide](reproduce.md). The base revision is `16e3e0e`.

## Upstream report

Floris Smit (@florissmit10) reported an MQTT 5 liveness failure after a broker
disappeared without sending a TCP reset. The client was publishing roughly
16 KiB at 10 Hz. A peer that disappears or stops reading can fill the local TCP
send buffer. A write or flush waiting on that buffer can hold the current
`EventLoop::poll()` inside the selected write branch. Keepalive processing and
the missing-PINGRESP check then never get a turn, and reconnection waits for a
transport error. The report observed roughly 15 minutes before Linux gave up.
A local reproduction can reply with CONNACK and then hold the socket open
without reading. [Upstream issue #1078](https://github.com/bytebeamio/rumqtt/issues/1078)

Floris's upstream PR wraps the MQTT 5 event-loop write and flush in
`tokio::time::timeout` using `MqttOptions::connection_timeout`. It introduces
`ConnectionError::FlushTimeout` and includes a stalled TCP peer test.
[Upstream PR #1079](https://github.com/bytebeamio/rumqtt/pull/1079)

In this fork, MQTT 3.1.1 already bounds its explicit outbound flush.
`Framed::feed` can flush at its backpressure boundary before that guard starts.
Ordinary MQTT 5 writes and flushes lack the explicit outbound deadline. Both
clients already have separate automatic-response deadlines.

## Preserved implementation

The branch applies the archived `transport.patch` byte for byte. A shared
adapter sits between `Framed` and the boxed transport in both clients. The
adapter is inactive during the MQTT handshake. On establishment, it takes its
interval from `NetworkOptions::connection_timeout`, which defaults to five
seconds. The existing connection, explicit MQTT 3.1.1 flush, and automatic
response timeouts remain in place.

The adapter polls the underlying write or flush first. Immediately ready I/O
with no outstanding wait returns without constructing a timer, reading the
clock, allocating, or synchronizing. The first `Pending` constructs and polls
one boxed Tokio sleep. Further pending polls reuse the sleep. A ready result
clears it. If the transport remains pending when the sleep expires, the adapter
returns an I/O error with kind `TimedOut`. When expiry and readiness occur on
the same poll, the underlying ready result wins. Reads and transport shutdown
pass through. A cooperative yield can also produce `Pending`.

This covers the underlying writes issued by explicit flush and by implicit
flush during feed. The timer measures a period of transport inactivity.
A batch that continues to make progress may run longer than the interval.
The abandoned fork implementation shared an absolute deadline across all
packet feeds and the final flush, checked the clock at I/O poll boundaries,
and owned transport retirement and notice bookkeeping across cancellation.
The pending-only prototype omits that machinery. The transport sits below
both clients' framing, so coverage follows existing write paths. Zero follows
the prototype's Tokio sleep behavior on `Pending` and still permits ready
I/O. Its interaction with the existing timeout rules needs validation.

## Performance decision

The final recheck comprised 36 in-process, 36 Mosquitto throughput, and 24
paced latency workloads. It covered both MQTT versions, QoS 0 through 2,
request batches of 1 and 32, and 0-, 64-, and 4096-byte payloads for throughput.
Paced latency used 64 and 4096 bytes for the message timestamp. The locked
release builds ran in alternating order on pinned cores. The TCP harness verified
subscriber delivery and protocol completions for both builds. The report
gives absolute medians, paired changes, 95% confidence intervals, and separate
confirmation and same-binary control results. [Full results](results.md) ·
[Machine-readable matrix](matrix.csv)

| In-process MQTT 3.1.1, QoS 0, batch 32, empty payload | Pairs | Throughput change | CPU per message change |
| --- | ---: | ---: | ---: |
| Main run | 12 | −3.45% | +3.61% |
| Longer confirmation | 18 | −3.66% | +3.80% |
| Focused repeat | 36 | −3.64% | +3.79% |

The focused repeat measured 2.008 to 1.921 million messages/sec and 497.2 to
520.8 ns/message. Its paired 95% intervals were −4.67% to −2.39% for throughput
and +2.49% to +4.88% for CPU per message. The slowdown reproduced across
all three runs. Both focused intervals cross the 3% boundary, so the exact
size of the loss relative to the budget is inconclusive. An inconclusive result
does not clear the adoption gate. The decision applies to each workload and
metric individually. Improvements elsewhere cannot offset this workload.

## Validation still required

The benchmark builds and delivery checks exercised healthy in-process and
plain TCP connections. A default-feature `cargo check` for both Rust clients
also passed when the branch was prepared. The comprehensive validation below
was deferred at the performance gate.

- Prove a stalled TCP peer times out and a subsequent connection can complete
  work. Exercise blocked write and flush independently, including implicit
  flush during feed, cancellation, progress resetting the timer, zero timeout,
  and the race between the new timer and the existing guards.
- Verify transport retirement and error classification after expiry. A pending
  timer lives on the adapter and can survive a cancelled future. Confirm that
  the next operation receives the intended budget and that a timed-out
  transport is dropped before it can be reused.
- Check ordering, QoS 0 delivery uncertainty, QoS 1/2 retries and session
  replay, subscription and publish notices, packet identifiers, admission
  reservations, and `Connection::recv_timeout`.
- Check graceful and ordered shutdown, including the known baseline cleanup
  bypass when a failed immediate DISCONNECT supersedes an ordered fence.
  The isolated cleanup and committed-notice fixes are preserved separately
  from the experimental source.
- Exercise custom transports, supported TLS and WebSocket backends, platforms,
  feature combinations, and native-wrapper parity. Run the relevant regression
  suites, formatting and Clippy checks, and MSRV and API compatibility checks
  before considering adoption.

## Future reconsideration

A sustained lack of transport progress is sufficient to trigger the original
failure. Retain this narrower policy if the issue warrants another design.
Establish the per-workload performance gate first, including empty-payload
MQTT 3.1.1 batches. The in-process repeat reproduced the slowdown without relying
on the noisy TCP measurements. The earlier hardware counters showed extra
cycles with only a small increase in retired instructions in the MQTT 5
batched workload. Those counters did not identify a cause or a supported local
optimization. Compare on another host and use same-binary controls for noisy
TCP scenarios before attributing effects to a particular branch or timer.

On Linux, a deployment may opt into `TCP_USER_TIMEOUT` through the existing
socket connector. The local probe showed no reproducible loopback regression.
The kernel setting covers queued data held by a zero receive window or
unacknowledged TCP data. It leaves custom transports and higher-level flushes
without queued TCP data outside its scope. [Linux tcp(7)](https://www.man7.org/linux/man-pages/man7/tcp.7.html)

## Evidence

- [Final recheck archive](evidence/pending-only-recheck.zip) contains the
  exact prototype patch, benchmark instrumentation, raw samples
  (`*-main.jsonl`, `*-confirm.jsonl`, `duplex-limit.jsonl`, `tcp-aa.jsonl`),
  environment and binary hashes, the delivery harness, analysis scripts, and
  validation logs.
- [Earlier investigations](evidence/pre-recheck-closeout.zip) contain the
  original absolute-deadline patches and regression tests, earlier benchmark
  data and ablations, other prototypes, and the independent ordered-disconnect
  and notice-completion probes and candidate fixes. They are historical
  evidence.
