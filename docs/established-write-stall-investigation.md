# Established-connection write stalls

The general-purpose write-timeout change was deferred after comparison with
baseline `16e3e0e`. The [backpressure recipe](recipes/backpressure.md#stalled-socket-writes)
describes the current limitation and the Linux TCP mitigation available through
the existing socket connector.

Floris Smit (@florissmit10) reported that a broker disappeared without sending
a TCP reset while the client published roughly 16 KiB at 10 Hz. The TCP send
buffer filled and the MQTT 5 poll stayed in a write or flush. Keepalive never
got a turn, and the client waited roughly 15 minutes for the kernel to report
transport failure in that deployment. The upstream proposal bounds MQTT 5
writes and flushes in the event loop. [Upstream issue #1078](https://github.com/bytebeamio/rumqtt/issues/1078) ·
[Upstream PR #1079](https://github.com/bytebeamio/rumqtt/pull/1079)

## Approaches and performance

The original prototype used an absolute budget across feed and flush, tracked
partially processed batches across cancellation, and retired the transport on
expiry. Even after optimization, it lost 13.5% and 15.9% unbatched QoS 0
throughput in MQTT 3.1.1 and MQTT 5, respectively.

The second pass started from the baseline. It used the existing release
benchmark harness, pinned execution, and compared paired samples for each
workload. It covered both protocols, QoS 0–2, request batches of one and 32,
64-byte payloads plus empty unbatched QoS 0, and unbatched QoS 0 over loopback
TCP. The results represent one Linux host.

| Prototype | Healthy MQTT 5 QoS 0 workload | Throughput | CPU per message |
| --- | --- | ---: | ---: |
| Minimal eager Tokio timeout | Unbatched | −9.3% | +10.1% |
| Pending-only timer at the sink | Unbatched | −4.1% | +4.2% |
| Pending-only timer at the transport | Unbatched | +0.5% | −0.7% |
| Pending-only timer at the transport | Batch 32, repeat run | −2.4% | +2.6% |
| Pending-only timer inside the boxed socket | Unbatched | −2.4% | +2.5% |

In that pass, the MQTT 5 QoS 0 batch-32 transport result lost 2.2% throughput
and used 2.3% more CPU per message. Both estimates exceeded the then-current
2% gate again in the 22-pair repeat, with intervals that spanned the threshold.
The narrower Linux `TCP_USER_TIMEOUT` probe showed no reproducible loss on
healthy loopback.

### Independent recheck at 3%

The recheck rebuilt the exact pending-only transport prototype against
`16e3e0e`. It covered 36 in-process, 36 Mosquitto throughput, and 24 paced
latency workloads, including QoS 0, 1 and 2 and batch sizes 1 and 32 in both
MQTT versions. The throughput matrix used 0-, 64-, and 4096-byte payloads.
TCP samples verified subscriber delivery and protocol completions. Paired
release runs alternated build order on pinned cores.

| In-process MQTT 3.1.1 QoS 0, batch 32, empty payload | Pairs | Throughput change | CPU per message change |
| --- | ---: | ---: | ---: |
| Main run | 12 | −3.45% | +3.61% |
| Longer confirmation | 18 | −3.66% | +3.80% |
| Focused repeat | 36 | −3.64% | +3.79% |

The focused repeat measured 2.008 to 1.921 million messages/sec and 497.2 to
520.8 ns/message. Its 95% paired intervals were −4.67% to −2.39% for throughput
and +2.49% to +4.88% for CPU. The slowdown reproduced, and its exact magnitude
relative to 3% remains inconclusive. The candidate therefore did not clear the
gate. The earlier MQTT 5 batch-32, 64-byte QoS 0 concern fell within 3% in the
longer repeat. Several TCP cases remained inconclusive, and a same-binary
control exposed substantial run-to-run variation. Comprehensive correctness,
feature compatibility, Clippy, MSRV, and parity validation stayed gated on a
passing candidate.

### Transport design and remaining work

A timer armed only when the transport yields `Poll::Pending` can address a
sustained full-buffer stall and let a slowly progressing operation continue.
There is no need to impose a new absolute batch deadline to address that
failure. The transport probes left the existing MQTT 3.1.1 explicit flush and
automatic response deadlines in place. Immediately ready I/O constructed no
timer. The adapter added 24 bytes to each event loop and left the `poll()`
future sizes unchanged.

A future timeout should still take the existing connection-loss path. If a
batch partially writes before failing, a tracked QoS 0 flush failure leaves
delivery uncertain. Unacknowledged QoS 1/2 work follows the existing replay
rules for a resumed session, and already committed acknowledgements should
still complete their notices. A synchronous receive timeout can park the
in-flight poll without cancelling the write.

## Correctness findings

Two defects reproduced on the untouched baseline in both protocol versions.
Their small candidate fixes passed the corresponding regression probes in a
scratch checkout and are available for separate review.

- **Immediate shutdown can leave a failed transport attached.** When an
  immediate DISCONNECT supersedes an ordered shutdown fence, the early return
  bypasses normal connection-loss cleanup. A synthetic `BrokenPipe` on the
  DISCONNECT flush left the transport attached even though the ordered notice
  had resolved as superseded. Routing the result through the existing cleanup
  handles the failure without a new timeout.
- **Cancelling a response flush can lose a committed publish completion.** A
  broker PUBACK can finish the tracked exchange and checkpoint before a blocked
  response flush. Dropping that poll drops the collected notice sender before
  it can report QoS 1 completion. An owner for the notices that completes them
  on drop after successful checkpointing addresses this case without changing
  write deadlines.

The baseline also applies `disconnect_with_timeout` to draining admitted
work, then sends the final DISCONNECT outside that drain budget. A deadline for
the final write would require a separate decision about the scope of the
graceful-shutdown timeout. Ordered shutdown has its own deadline.

The absolute-deadline experiments introduced additional requirements.
The first helper let continuously ready operations exceed the proposed absolute
budget because it only checked time after `Pending`. Later versions added
checks at poll boundaries. The cancellation guard also needed an explicit
resume path to keep a fully buffered response flush resumable without carrying
a stale deadline into another batch. These changes addressed the proposed
strict budget and transport-retirement policy. The baseline response guard
restores the previous deadline when a poll is dropped.

## Retained evidence

The local branch `experimental/transport-write-timeout` preserves the exact
pending-only prototype for review. It is experimental and is not ready to merge.
Its `docs/experiments/transport-write-timeout/` directory contains the complete
matrix, reproducible commands, raw samples, and earlier evidence. View the
report without changing checkouts with
`git show experimental/transport-write-timeout:docs/experiments/transport-write-timeout/results.md`.

The originating checkout's Git common directory contains
`write-timeout-investigation/16e3e0e/`. It holds the exact staged and unstaged
patches, the strict deadline implementation and its unit and TCP regression
tests, the simpler prototypes, raw benchmark samples, analysis and profiling
scripts, and the isolated correctness patches with their baseline and
candidate test logs. The final repeat and same-binary control are under
`three-percent-recheck/` in that directory. The archived patches apply
against `16e3e0e`.
