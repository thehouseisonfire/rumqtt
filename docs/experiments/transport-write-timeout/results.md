# Pending-only transport timeout performance recheck

The production candidate was recovered verbatim from `patches/transport.patch` in the prior archive. Both release publish-path binaries matched the earlier build hashes byte for byte. The only staged workspace changes at the start were documentation, so `16e3e0e` is also the contemporary code baseline. The current workspace served neither as a benchmark build directory nor as the experimental source tree.

## Measurement

- Locked release builds use the repository release profile, one codegen unit and LTO. All timed clients used one Tokio worker, with the whole client process pinned to CPU 10. Mosquitto 2.1.2 used CPU 11. Workloads ran serially and builds rotated within each pair. Workload order was shuffled independently in each block.
- In-process samples use the archived instrumentation on the maintained `rumqtt-bench client publish-path` command. The peer counts QoS 0 deliveries and emits the required replies for QoS 1/2. Each invocation has one warmup round and one measured round. The raw output records the exact command, message counts, CPU, and future sizes.
- Saturated TCP samples use a benchmark-only fixed-delivery harness derived from the maintained throughput workload. Each sample uses one publisher and one subscriber after CONNACK and SUBACK, with a warmup of one third the fixed measured count on separate connections. It finishes after the subscriber receives the exact number of messages and the client event loops report the appropriate publish and acknowledgement completions. Both processes use the same Mosquitto build and config. CPU time is for the benchmark process (publisher and subscriber), while Mosquitto CPU is excluded. Client defaults and socket tuning are identical within each pair.
- A preliminary smoke test exposed Mosquitto's default 20-message receive quota in MQTT 3.1.1 QoS 2. With the client's default 100 in flight, the broker dropped deliveries while still finishing the publisher handshakes, in both builds. The measured broker config sets its in-flight limit to 100 for both builds and keeps the delivery queue uncapped. Every timed run asserts delivered message count, payload size, and QoS. The incomplete smoke probes are excluded.
- Paced TCP latency uses 900 measured deliveries at a nominal 2,000 messages/sec, with a 400-message warmup. It embeds a monotonic timestamp in the first eight bytes. Empty payloads are covered by both throughput matrices. Latencies include time from application send to subscriber event. At this pace a configured batch limit of 32 can still produce smaller batches. Latency percentages and paced delivery rate are descriptive, while CPU per message is evaluated against the budget.
- Main workloads use 12 paired runs per throughput case and 10 per latency case. Confirmation uses new seeds and a fresh broker. Throughput repeats double the fixed work per sample to reduce fixed setup and tail effects. Repeats select workloads with an adverse estimate of at least 2%, or at least 1.25% with a confidence interval extending beyond 3%. Three workload cases from the earlier investigation are also repeated.
- Absolute values are medians. The percentage is the median of paired ratios, which need not equal the ratio of absolute medians. Brackets show two-sided 95% percentile bootstrap intervals from 10,000 paired resamples. The CSV also gives confidence intervals for the absolute medians. A throughput interval must bound the loss at or below 3%, and a CPU interval must bound the increase at or below 3%, to establish compliance in the workload. An interval spanning the threshold is inconclusive. No cross-workload average is used.
## Assessment

Defer the pending-only transport timeout under the 3% budget. The in-process
MQTT 3.1.1, QoS 0, batch 32, empty-payload workload returned adverse point
estimates above 3% for both throughput and CPU per message in the 12-pair
main run, the 18-pair confirmation, and the 36-pair focused repeat. The focused
repeat measured 2.008 million to 1.921 million messages/sec and 497.2 to 520.8
ns/message. The paired changes were −3.64% throughput with a 95% interval of
[−4.67%, −2.39%] and +3.79% CPU with [+2.49%, +4.88%]. The slowdown reproduced.
Its magnitude relative to the 3% cutoff remains inconclusive.

The earlier MQTT 5, QoS 0, batch 32, 64-byte concern fell inside the budget
in the longer repeat. A separate gain or passing case does not offset the
MQTT 3.1.1 result. No measured paired interval was wholly on the adverse
side of 3%, and several other cases remain inconclusive.

In TCP, the same MQTT 3.1.1 empty-payload batch showed +40.82% CPU per message
in the primary run and +6.62% on repeat. With the baseline binary in both
positions, the same workload produced −12.91% throughput and −18.31% CPU
per message at the medians. The control shows substantial variation even
without a code change. The size of the TCP effect remains uncertain. The
MQTT 5, QoS 2, batch 32, empty-payload throughput loss was −8.92% in the
primary run and −1.86% on repeat, both with wide intervals.

The adapter left the measured `poll()` futures at 2,088 bytes (MQTT 3.1.1)
and 5,040 bytes (MQTT 5). It added 24 bytes to the event loop in each client.
The data do not identify a localized optimization likely to bring every
workload inside the budget. The experiment ended after the bounded repeats.

The full matrix is below. Comprehensive correctness and compatibility tests,
including regression, Clippy, MSRV, and parity checks, remain gated on a
candidate that satisfies the performance limit. The verified delivery and
QoS counts in these benchmarks apply to healthy connections. The tested
prototype and the benchmark-only harness are available as artifacts.
## Prototype scope

The archived wrapper sits between `Framed` and the boxed transport shared by
the two clients. It leaves the connection handshake outside the new policy
and enables the stall interval only after successful establishment. Once
enabled, it polls the transport first. Immediately ready reads pass through.
An immediately ready write or flush with no outstanding wait takes a branch
without a clock read, timer construction, allocation, or synchronization.
The first write or flush that returns `Pending` allocates and polls a Tokio
sleep. Further pending polls reuse it. A ready result clears it, so later
stall intervals get independent budgets. A transport can return Pending for
a cooperative yield as well as actual backpressure.

The framed sink calls the wrapper for buffered writes and the underlying
flush. Crossing the sink's backpressure boundary can invoke the same flush
inside feed. The wrapper therefore covers the reported permanent stall
without a new absolute batch budget or continuous-progress checks. Reads
and shutdown pass through. The wrapper reports a timed-out I/O error if the
socket is still pending when the sleep becomes ready. Expiry is cooperative
and yields to a transport that reports readiness on that same poll.

The recovered patch is a performance probe. Validation for adoption would
still need to cover interaction with the pre-existing v4 flush and
response deadlines, repolling after cancellation, error normalization and
transport retirement, including the already known ordered immediate
disconnect cleanup bypass. The probe alone does not establish these
properties. The ordinary throughput benchmarks are not stalled-peer or
session-recovery tests.


## In-process throughput

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 1 | 0 | 12 | 1,355 → 1,359<br>+0.36% [-2.03, +2.75] | 736.5 → 733.9<br>-0.36% [-2.70, +2.05] |
| 3.1.1 | 0 | 1 | 64 | 12 | 1,299 → 1,312<br>+1.56% [-0.30, +2.25] | 768.5 → 760.7<br>-1.54% [-2.21, +0.33] |
| 3.1.1 | 0 | 1 | 4096 | 12 | 734 → 757<br>+2.99% [+2.33, +4.34] | 1,359.1 → 1,317.9<br>-2.86% [-4.14, -2.26] |
| 3.1.1 | 0 | 32 | 0 | 12 | 1,990 → 1,908<br>-3.45% [-5.01, -2.07] | 501.5 → 523.1<br>+3.61% [+2.13, +5.30] |
| 3.1.1 | 0 | 32 | 64 | 12 | 1,816 → 1,791<br>-1.11% [-2.90, +1.48] | 549.4 → 557.3<br>+1.16% [-1.44, +2.99] |
| 3.1.1 | 0 | 32 | 4096 | 12 | 829 → 824<br>-0.11% [-2.89, +0.61] | 1,204.2 → 1,210.7<br>+0.08% [-0.63, +2.92] |
| 3.1.1 | 1 | 1 | 0 | 12 | 894 → 912<br>+3.04% [-2.07, +4.26] | 1,115.1 → 1,093.6<br>-2.94% [-4.09, +2.06] |
| 3.1.1 | 1 | 1 | 64 | 12 | 872 → 884<br>+1.64% [-0.10, +3.54] | 1,144.7 → 1,127.6<br>-1.59% [-3.43, +0.15] |
| 3.1.1 | 1 | 1 | 4096 | 12 | 576 → 582<br>+1.61% [-1.32, +2.53] | 1,731.8 → 1,714.6<br>-1.60% [-2.51, +1.31] |
| 3.1.1 | 1 | 32 | 0 | 12 | 1,156 → 1,140<br>-2.08% [-3.52, -0.13] | 863.3 → 874.5<br>+2.08% [+0.13, +3.71] |
| 3.1.1 | 1 | 32 | 64 | 12 | 1,130 → 1,114<br>-0.36% [-3.35, +0.81] | 882.3 → 894.5<br>+0.33% [-0.72, +3.42] |
| 3.1.1 | 1 | 32 | 4096 | 12 | 632 → 642<br>+1.86% [+0.41, +3.19] | 1,579.5 → 1,554.5<br>-1.86% [-3.08, -0.42] |
| 3.1.1 | 2 | 1 | 0 | 12 | 600 → 602<br>+1.27% [-1.96, +4.67] | 1,663.9 → 1,657.9<br>-1.29% [-4.41, +1.97] |
| 3.1.1 | 2 | 1 | 64 | 12 | 600 → 602<br>+0.40% [-1.81, +3.11] | 1,663.2 → 1,658.6<br>-0.45% [-3.00, +1.81] |
| 3.1.1 | 2 | 1 | 4096 | 12 | 443 → 448<br>+1.13% [+0.02, +2.15] | 2,255.8 → 2,226.4<br>-1.15% [-2.14, -0.00] |
| 3.1.1 | 2 | 32 | 0 | 12 | 713 → 710<br>-0.15% [-2.32, +3.75] | 1,398.8 → 1,405.0<br>+0.17% [-3.65, +2.36] |
| 3.1.1 | 2 | 32 | 64 | 12 | 710 → 708<br>-0.35% [-2.06, +4.68] | 1,405.3 → 1,408.9<br>+0.30% [-4.44, +2.14] |
| 3.1.1 | 2 | 32 | 4096 | 12 | 476 → 479<br>+0.64% [-0.91, +1.41] | 2,094.1 → 2,081.8<br>-0.69% [-1.40, +0.95] |
| 5 | 0 | 1 | 0 | 12 | 922 → 926<br>+0.20% [-1.05, +1.63] | 1,082.7 → 1,077.0<br>-0.20% [-1.60, +1.05] |
| 5 | 0 | 1 | 64 | 12 | 900 → 900<br>-0.38% [-1.36, +1.19] | 1,108.3 → 1,109.7<br>+0.39% [-1.05, +1.39] |
| 5 | 0 | 1 | 4096 | 12 | 590 → 588<br>-0.03% [-1.23, +0.57] | 1,690.4 → 1,696.5<br>+0.04% [-0.63, +1.26] |
| 5 | 0 | 32 | 0 | 12 | 1,173 → 1,143<br>-3.02% [-3.85, -1.45] | 849.9 → 872.9<br>+3.09% [+1.47, +3.99] |
| 5 | 0 | 32 | 64 | 12 | 1,150 → 1,113<br>-2.73% [-3.56, -0.78] | 867.2 → 896.4<br>+2.83% [+0.82, +3.71] |
| 5 | 0 | 32 | 4096 | 12 | 647 → 646<br>-0.73% [-2.68, +0.37] | 1,542.0 → 1,543.2<br>+0.69% [-0.40, +2.77] |
| 5 | 1 | 1 | 0 | 12 | 562 → 584<br>+3.85% [+2.63, +4.81] | 1,777.2 → 1,708.0<br>-3.72% [-4.56, -2.54] |
| 5 | 1 | 1 | 64 | 12 | 556 → 575<br>+3.09% [+2.74, +4.64] | 1,795.5 → 1,735.9<br>-2.99% [-4.44, -2.61] |
| 5 | 1 | 1 | 4096 | 12 | 407 → 409<br>-0.07% [-0.63, +1.16] | 2,454.9 → 2,441.8<br>+0.07% [-1.14, +0.61] |
| 5 | 1 | 32 | 0 | 12 | 717 → 709<br>-1.52% [-3.25, +0.26] | 1,390.2 → 1,406.3<br>+1.56% [-0.26, +3.32] |
| 5 | 1 | 32 | 64 | 12 | 706 → 679<br>-1.50% [-7.47, +0.50] | 1,412.7 → 1,469.5<br>+1.48% [-0.46, +8.10] |
| 5 | 1 | 32 | 4096 | 12 | 450 → 455<br>+0.65% [-0.52, +1.44] | 2,218.7 → 2,191.8<br>-0.63% [-1.46, +0.49] |
| 5 | 2 | 1 | 0 | 12 | 386 → 396<br>+2.79% [+1.44, +3.74] | 2,582.1 → 2,517.7<br>-2.71% [-3.66, -1.40] |
| 5 | 2 | 1 | 64 | 12 | 382 → 386<br>+1.08% [-1.84, +1.86] | 2,615.8 → 2,585.6<br>-1.04% [-1.82, +1.86] |
| 5 | 2 | 1 | 4096 | 12 | 305 → 308<br>+0.84% [-0.18, +1.84] | 3,271.6 → 3,239.9<br>-0.82% [-1.78, +0.18] |
| 5 | 2 | 32 | 0 | 12 | 456 → 450<br>-0.73% [-3.02, +0.71] | 2,186.8 → 2,217.6<br>+0.67% [-0.63, +3.09] |
| 5 | 2 | 32 | 64 | 12 | 454 → 451<br>-0.54% [-1.56, +0.25] | 2,197.5 → 2,211.5<br>+0.54% [-0.22, +1.58] |
| 5 | 2 | 32 | 4096 | 12 | 339 → 337<br>-0.11% [-1.32, +0.69] | 2,946.7 → 2,957.2<br>+0.13% [-0.68, +1.35] |

## Mosquitto throughput

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 1 | 0 | 12 | 546 → 580<br>+6.13% [+1.91, +9.15] | 1,414.0 → 1,307.0<br>-7.62% [-11.27, -3.22] |
| 3.1.1 | 0 | 1 | 64 | 12 | 524 → 567<br>+11.56% [+0.02, +22.17] | 1,441.5 → 1,282.5<br>-7.78% [-12.64, -6.03] |
| 3.1.1 | 0 | 1 | 4096 | 12 | 193 → 162<br>-8.12% [-25.55, +4.77] | 4,138.2 → 3,436.1<br>-10.02% [-19.80, -1.28] |
| 3.1.1 | 0 | 32 | 0 | 12 | 646 → 765<br>+0.97% [-0.71, +27.10] | 883.0 → 1,110.4<br>+40.82% [+2.17, +62.22] |
| 3.1.1 | 0 | 32 | 64 | 12 | 766 → 730<br>-0.49% [-13.20, +1.21] | 1,093.7 → 1,159.0<br>+1.08% [-1.55, +15.10] |
| 3.1.1 | 0 | 32 | 4096 | 12 | 165 → 162<br>+0.57% [-3.58, +1.90] | 3,095.3 → 2,966.9<br>-2.09% [-5.10, -0.57] |
| 3.1.1 | 1 | 1 | 0 | 12 | 201 → 227<br>+13.04% [-0.16, +19.70] | 3,471.4 → 3,026.3<br>-12.36% [-14.41, -5.57] |
| 3.1.1 | 1 | 1 | 64 | 12 | 190 → 209<br>+3.94% [-1.48, +16.90] | 3,480.0 → 3,057.5<br>-12.53% [-15.85, -8.06] |
| 3.1.1 | 1 | 1 | 4096 | 12 | 125 → 130<br>+2.88% [-18.30, +7.52] | 4,997.8 → 4,780.8<br>-1.40% [-4.53, +0.37] |
| 3.1.1 | 1 | 32 | 0 | 12 | 319 → 359<br>+14.35% [-11.36, +34.39] | 2,114.9 → 2,069.3<br>+1.23% [-5.25, +1.74] |
| 3.1.1 | 1 | 32 | 64 | 12 | 314 → 313<br>-0.54% [-12.59, +10.58] | 2,126.9 → 2,185.7<br>+0.84% [-0.54, +2.76] |
| 3.1.1 | 1 | 32 | 4096 | 12 | 128 → 129<br>+0.21% [-1.05, +1.89] | 4,758.0 → 4,732.9<br>-0.69% [-2.58, +0.78] |
| 3.1.1 | 2 | 1 | 0 | 12 | 104 → 138<br>+33.64% [+2.93, +46.36] | 4,405.5 → 4,555.7<br>+2.75% [-0.80, +7.91] |
| 3.1.1 | 2 | 1 | 64 | 12 | 110 → 124<br>+9.76% [+3.29, +40.02] | 4,622.4 → 4,616.2<br>-0.36% [-5.02, +2.94] |
| 3.1.1 | 2 | 1 | 4096 | 12 | 101 → 98<br>-3.36% [-14.23, +12.76] | 7,000.8 → 6,849.4<br>-1.52% [-10.63, +0.68] |
| 3.1.1 | 2 | 32 | 0 | 12 | 173 → 167<br>-5.51% [-14.34, +19.22] | 3,897.2 → 3,819.6<br>-1.07% [-3.56, +0.80] |
| 3.1.1 | 2 | 32 | 64 | 12 | 160 → 155<br>-3.67% [-15.44, +4.60] | 3,972.1 → 3,934.6<br>+0.37% [-3.10, +4.48] |
| 3.1.1 | 2 | 32 | 4096 | 12 | 94 → 98<br>+3.69% [-11.83, +27.71] | 6,744.7 → 6,461.3<br>-4.27% [-5.85, +2.30] |
| 5 | 0 | 1 | 0 | 12 | 403 → 429<br>+6.81% [+5.10, +8.26] | 2,077.3 → 1,923.0<br>-7.58% [-9.03, -6.07] |
| 5 | 0 | 1 | 64 | 12 | 385 → 418<br>+8.38% [+5.74, +11.03] | 2,177.7 → 1,976.0<br>-9.09% [-11.47, -6.39] |
| 5 | 0 | 1 | 4096 | 12 | 198 → 202<br>+3.97% [-3.34, +22.86] | 4,743.3 → 4,603.2<br>-0.28% [-5.05, +3.50] |
| 5 | 0 | 32 | 0 | 12 | 832 → 831<br>+0.58% [-1.18, +4.94] | 1,194.0 → 1,196.6<br>-0.80% [-3.61, +1.19] |
| 5 | 0 | 32 | 64 | 12 | 783 → 791<br>+0.95% [-0.04, +2.93] | 1,256.1 → 1,249.9<br>-0.45% [-3.94, -0.09] |
| 5 | 0 | 32 | 4096 | 12 | 162 → 163<br>-4.12% [-27.70, +5.80] | 3,812.5 → 3,661.2<br>-0.15% [-9.75, +2.64] |
| 5 | 1 | 1 | 0 | 12 | 128 → 147<br>+9.63% [+6.62, +20.19] | 5,397.7 → 4,858.2<br>-7.52% [-12.04, -7.00] |
| 5 | 1 | 1 | 64 | 12 | 130 → 138<br>+8.32% [+3.44, +9.86] | 5,488.1 → 5,062.9<br>-7.08% [-8.52, -5.17] |
| 5 | 1 | 1 | 4096 | 12 | 110 → 113<br>+3.20% [-1.87, +11.12] | 6,201.5 → 5,925.4<br>-4.48% [-6.22, -2.92] |
| 5 | 1 | 32 | 0 | 12 | 304 → 312<br>+2.76% [-1.04, +4.62] | 2,588.0 → 2,512.0<br>-2.94% [-4.86, -1.21] |
| 5 | 1 | 32 | 64 | 12 | 291 → 279<br>+0.40% [-7.46, +6.89] | 2,743.7 → 2,667.9<br>-2.86% [-4.53, -1.15] |
| 5 | 1 | 32 | 4096 | 12 | 118 → 120<br>+2.86% [-10.70, +10.69] | 5,724.4 → 5,546.8<br>-4.47% [-6.59, +3.91] |
| 5 | 2 | 1 | 0 | 12 | 107 → 135<br>+27.24% [+23.08, +32.93] | 7,060.2 → 5,908.8<br>-17.85% [-20.91, -14.28] |
| 5 | 2 | 1 | 64 | 12 | 108 → 129<br>+16.92% [+10.54, +26.79] | 7,075.3 → 6,184.7<br>-11.67% [-16.75, -9.92] |
| 5 | 2 | 1 | 4096 | 12 | 86 → 82<br>-1.99% [-11.23, +11.79] | 8,632.2 → 8,351.5<br>-3.21% [-6.80, +1.49] |
| 5 | 2 | 32 | 0 | 12 | 186 → 166<br>-8.92% [-14.80, +3.81] | 4,575.1 → 4,356.4<br>-4.74% [-5.46, -1.85] |
| 5 | 2 | 32 | 64 | 12 | 173 → 178<br>+0.45% [-2.73, +6.63] | 4,636.2 → 4,542.7<br>-3.37% [-4.64, -2.16] |
| 5 | 2 | 32 | 4096 | 12 | 85 → 92<br>+17.61% [+0.78, +35.23] | 7,812.2 → 7,480.7<br>-3.32% [-5.42, -2.55] |

## Paced Mosquitto latency

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) | p50 (µs) | p95 (µs) | p99 (µs) |
| --- | ---: | ---: | ---: | ---: | --- | --- | --- | --- | --- |
| 3.1.1 | 0 | 1 | 64 | 10 | 2.00 → 2.00<br>-0.00% [-0.24, +0.11] | 25,141.7 → 23,922.2<br>-2.41% [-5.14, +4.32] | 79.8 → 72.9<br>+2.40% [-18.56, +29.32] | 18,667.9 → 18,450.7<br>-0.63% [-3.29, +44.54] | 36,268.3 → 36,438.1<br>+0.97% [-1.44, +15.13] |
| 3.1.1 | 0 | 1 | 4096 | 10 | 1.71 → 1.71<br>+0.02% [-3.61, +4.06] | 20,963.3 → 20,084.4<br>-1.82% [-13.27, +5.75] | 4,619.4 → 2,435.2<br>-25.59% [-58.00, +41.02] | 10,735.7 → 5,719.5<br>-30.15% [-49.75, +21.27] | 40,336.7 → 5,925.5<br>-42.94% [-89.15, +355.88] |
| 3.1.1 | 0 | 32 | 64 | 10 | 2.00 → 2.00<br>-0.11% [-0.22, +0.03] | 21,892.8 → 20,534.4<br>-6.81% [-13.16, -0.07] | 87.2 → 49.7<br>-10.39% [-33.19, +0.80] | 18,916.4 → 18,249.9<br>-4.58% [-27.36, +1.77] | 36,499.3 → 36,278.4<br>-0.46% [-16.35, +0.32] |
| 3.1.1 | 0 | 32 | 4096 | 10 | 1.70 → 1.70<br>-0.15% [-4.00, +0.51] | 21,502.2 → 20,712.2<br>-3.89% [-5.58, +4.99] | 5,666.9 → 4,435.9<br>-25.79% [-46.01, +17.11] | 11,280.9 → 7,967.6<br>-17.13% [-48.79, +11.37] | 40,433.2 → 10,109.9<br>-43.77% [-85.72, +119.26] |
| 3.1.1 | 1 | 1 | 64 | 10 | 1.83 → 1.83<br>+0.01% [-0.03, +0.04] | 28,573.3 → 29,744.4<br>+2.21% [-3.36, +6.17] | 51.3 → 54.3<br>-2.42% [-14.99, +25.94] | 134.9 → 134.3<br>-0.17% [-3.67, +5.43] | 3,534.7 → 3,641.3<br>+1.09% [-5.07, +17.11] |
| 3.1.1 | 1 | 1 | 4096 | 10 | 1.83 → 1.83<br>+0.04% [-0.08, +0.19] | 33,511.1 → 31,491.1<br>-2.37% [-7.95, +1.10] | 67.5 → 54.6<br>-4.87% [-22.39, +12.88] | 136.1 → 133.2<br>-1.53% [-3.81, -0.86] | 162.6 → 167.3<br>+5.66% [-30.00, +321.42] |
| 3.1.1 | 1 | 32 | 64 | 10 | 1.83 → 1.83<br>-0.13% [-0.22, +0.11] | 29,901.7 → 29,797.8<br>-1.08% [-7.91, +2.75] | 71.1 → 58.9<br>-6.30% [-15.04, +1.45] | 128.0 → 128.9<br>+0.77% [-1.89, +1.50] | 4,000.6 → 3,576.9<br>-1.06% [-10.09, +4.60] |
| 3.1.1 | 1 | 32 | 4096 | 10 | 1.83 → 1.83<br>+0.06% [-0.08, +0.18] | 30,693.9 → 30,862.2<br>-1.26% [-5.49, +1.02] | 57.6 → 56.2<br>-0.10% [-7.75, +12.72] | 133.6 → 128.9<br>-3.47% [-6.86, -0.10] | 169.8 → 193.3<br>-11.57% [-46.13, +93.70] |
| 3.1.1 | 2 | 1 | 64 | 10 | 1.83 → 1.83<br>+0.00% [-0.02, +0.06] | 35,786.1 → 35,010.6<br>-0.24% [-3.25, +1.74] | 63.5 → 65.3<br>-1.74% [-7.50, +21.29] | 147.3 → 150.4<br>-0.15% [-4.53, +3.94] | 4,603.4 → 4,757.9<br>+0.05% [-9.11, +33.46] |
| 3.1.1 | 2 | 1 | 4096 | 10 | 1.83 → 1.83<br>+0.17% [-0.09, +0.23] | 39,897.2 → 40,878.3<br>+1.10% [-1.16, +5.93] | 75.7 → 79.1<br>+5.27% [-9.62, +19.58] | 149.9 → 145.2<br>-2.16% [-6.52, +2.31] | 176.5 → 176.8<br>+4.74% [-25.80, +22.13] |
| 3.1.1 | 2 | 32 | 64 | 10 | 1.83 → 1.83<br>+0.14% [-0.18, +7.97] | 30,269.4 → 30,661.7<br>-1.09% [-4.65, +5.09] | 148.5 → 149.8<br>+1.18% [-2.44, +2.67] | 1,307.5 → 1,307.7<br>+0.06% [-0.23, +0.65] | 5,679.6 → 4,912.1<br>-2.60% [-16.39, +7.21] |
| 3.1.1 | 2 | 32 | 4096 | 10 | 1.83 → 1.83<br>+0.04% [-3.69, +7.94] | 36,738.9 → 35,915.6<br>-3.08% [-6.40, -0.79] | 148.6 → 148.8<br>+0.11% [-2.91, +2.39] | 1,315.7 → 1,315.8<br>-0.47% [-0.88, +0.10] | 1,355.3 → 1,372.6<br>-0.95% [-25.19, +257.74] |
| 5 | 0 | 1 | 64 | 10 | 2.00 → 2.00<br>+0.07% [-0.05, +0.16] | 28,462.2 → 26,550.0<br>-3.50% [-10.79, +1.04] | 76.4 → 71.6<br>-1.08% [-17.50, +17.47] | 18,594.1 → 18,680.1<br>+0.39% [-22.75, +3.52] | 36,347.0 → 36,152.4<br>+0.01% [-7.47, +0.61] |
| 5 | 0 | 1 | 4096 | 10 | 1.70 → 1.70<br>+0.13% [-3.80, +0.59] | 25,532.8 → 25,612.8<br>-5.19% [-12.63, +5.78] | 2,485.0 → 2,470.2<br>-1.30% [-20.75, +1.34] | 5,855.2 → 5,679.6<br>-2.51% [-6.77, +0.68] | 6,417.1 → 5,834.2<br>-1.35% [-43.68, +39.52] |
| 5 | 0 | 32 | 64 | 10 | 2.00 → 2.00<br>+0.05% [-0.04, +0.13] | 24,744.4 → 23,065.6<br>-2.43% [-9.70, +0.18] | 64.8 → 64.8<br>+1.12% [-3.24, +51.28] | 18,411.8 → 18,710.5<br>+1.63% [-2.42, +63.12] | 36,284.3 → 36,174.6<br>-0.01% [-0.66, +13.78] |
| 5 | 0 | 32 | 4096 | 10 | 1.71 → 1.71<br>-0.11% [-7.69, +7.39] | 21,345.0 → 24,293.9<br>+1.01% [-6.50, +19.14] | 5,640.6 → 5,559.4<br>-2.92% [-31.71, +7.90] | 10,670.3 → 10,391.7<br>-2.88% [-16.71, +7.55] | 38,657.9 → 40,472.8<br>+1.07% [-4.40, +9.41] |
| 5 | 1 | 1 | 64 | 10 | 1.83 → 1.83<br>+0.05% [-0.03, +0.19] | 33,278.9 → 34,064.4<br>+1.36% [-3.76, +6.67] | 67.7 → 74.5<br>+6.88% [-0.99, +19.76] | 138.8 → 137.1<br>-1.44% [-3.66, +6.71] | 3,570.8 → 3,543.0<br>-2.53% [-11.94, +2.20] |
| 5 | 1 | 1 | 4096 | 10 | 1.83 → 1.83<br>+0.00% [-0.10, +0.18] | 34,898.9 → 34,289.4<br>+0.82% [-11.64, +4.67] | 65.3 → 66.2<br>+1.37% [-14.60, +17.37] | 135.4 → 137.3<br>+0.25% [-10.02, +4.67] | 177.0 → 155.1<br>-14.68% [-46.77, -2.53] |
| 5 | 1 | 32 | 64 | 10 | 1.83 → 1.83<br>-0.09% [-0.23, +0.01] | 29,481.1 → 30,778.9<br>-0.11% [-4.40, +7.20] | 52.5 → 54.7<br>+1.22% [-2.32, +28.23] | 131.4 → 131.9<br>-0.77% [-3.41, +2.68] | 3,671.5 → 3,474.0<br>-6.39% [-21.16, +13.96] |
| 5 | 1 | 32 | 4096 | 10 | 1.83 → 1.83<br>+0.06% [-0.11, +0.17] | 35,422.8 → 35,652.2<br>-2.69% [-8.35, +2.28] | 71.9 → 73.2<br>-3.61% [-13.14, +1.69] | 136.2 → 135.0<br>-0.74% [-2.76, +2.60] | 317.1 → 155.2<br>-23.79% [-62.17, +0.72] |
| 5 | 2 | 1 | 64 | 10 | 1.83 → 1.83<br>+0.19% [-0.10, +0.25] | 38,996.7 → 39,848.9<br>-3.16% [-5.94, +0.54] | 69.3 → 72.7<br>-2.10% [-5.27, +6.27] | 155.2 → 154.2<br>-1.39% [-3.95, +3.53] | 4,774.1 → 3,612.7<br>-23.73% [-30.35, -0.44] |
| 5 | 2 | 1 | 4096 | 10 | 1.83 → 1.83<br>-0.02% [-0.14, +0.11] | 44,711.1 → 43,295.0<br>-1.59% [-7.29, +1.38] | 76.4 → 75.7<br>-1.33% [-10.57, +18.30] | 159.0 → 156.2<br>-1.19% [-6.51, +4.10] | 221.6 → 265.5<br>+3.77% [-37.07, +56.02] |
| 5 | 2 | 32 | 64 | 10 | 1.83 → 1.83<br>-0.13% [-3.94, +0.06] | 35,938.3 → 35,412.2<br>-0.52% [-3.99, +4.43] | 152.2 → 152.5<br>+0.24% [-2.97, +3.43] | 1,324.3 → 1,325.2<br>-0.05% [-0.34, +0.36] | 4,684.6 → 4,648.3<br>-0.23% [-30.49, +13.64] |
| 5 | 2 | 32 | 4096 | 10 | 1.83 → 1.83<br>+0.07% [-0.22, +0.40] | 39,854.4 → 38,311.7<br>+0.14% [-4.41, +3.02] | 155.9 → 152.4<br>-2.23% [-3.33, +1.49] | 1,322.4 → 1,321.6<br>-0.52% [-1.13, +0.10] | 1,379.2 → 1,364.7<br>-2.78% [-16.54, +3.57] |

## In-process confirmation

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 32 | 0 | 18 | 2,003 → 1,932<br>-3.66% [-5.31, -1.65] | 498.4 → 516.5<br>+3.80% [+1.69, +5.62] |
| 3.1.1 | 1 | 32 | 0 | 18 | 1,128 → 1,123<br>-0.77% [-2.23, +1.06] | 883.8 → 888.0<br>+0.73% [-1.06, +2.32] |
| 3.1.1 | 1 | 32 | 64 | 18 | 1,106 → 1,089<br>+0.85% [-2.97, +2.32] | 902.0 → 916.2<br>-0.83% [-2.27, +3.12] |
| 5 | 0 | 32 | 0 | 18 | 1,140 → 1,112<br>-2.29% [-3.46, -1.72] | 874.8 → 897.2<br>+2.35% [+1.74, +3.54] |
| 5 | 0 | 32 | 64 | 18 | 1,101 → 1,082<br>-1.50% [-2.69, -0.60] | 906.4 → 921.6<br>+1.57% [+0.60, +2.77] |
| 5 | 1 | 32 | 0 | 18 | 720 → 709<br>-1.89% [-2.19, -1.03] | 1,385.0 → 1,407.3<br>+1.92% [+1.02, +2.24] |
| 5 | 1 | 32 | 64 | 18 | 702 → 689<br>-2.19% [-3.00, -0.90] | 1,420.8 → 1,448.6<br>+2.24% [+0.96, +3.14] |

## Mosquitto throughput confirmation

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 1 | 4096 | 16 | 196 → 190<br>-3.05% [-8.11, +0.45] | 3,566.8 → 3,428.5<br>-5.08% [-8.53, -1.18] |
| 3.1.1 | 0 | 32 | 0 | 16 | 768 → 764<br>+0.08% [-8.51, +5.91] | 1,080.3 → 1,092.5<br>+6.62% [+1.11, +27.47] |
| 3.1.1 | 2 | 1 | 0 | 16 | 111 → 132<br>+16.29% [+0.73, +26.17] | 4,474.1 → 4,456.7<br>-0.87% [-3.31, +4.98] |
| 3.1.1 | 2 | 1 | 4096 | 16 | 107 → 115<br>+3.27% [-4.29, +17.35] | 7,106.2 → 6,859.4<br>-2.79% [-4.41, -0.84] |
| 3.1.1 | 2 | 32 | 0 | 16 | 181 → 176<br>-3.80% [-11.60, +5.18] | 3,990.2 → 4,016.9<br>-0.48% [-1.77, +2.24] |
| 3.1.1 | 2 | 32 | 64 | 16 | 176 → 168<br>-4.30% [-8.72, +5.85] | 4,075.6 → 4,094.2<br>+1.16% [-1.86, +3.36] |
| 5 | 0 | 32 | 4096 | 16 | 182 → 188<br>-1.11% [-7.73, +9.01] | 3,804.1 → 3,705.7<br>-5.78% [-7.36, +1.38] |
| 5 | 2 | 1 | 4096 | 16 | 87 → 93<br>+7.70% [+0.51, +12.24] | 8,787.2 → 8,363.3<br>-3.63% [-5.05, -3.06] |
| 5 | 2 | 32 | 0 | 16 | 187 → 183<br>-1.86% [-8.93, +3.88] | 4,517.8 → 4,314.8<br>-4.28% [-4.85, -3.66] |

## Paced Mosquitto confirmation

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) | p50 (µs) | p95 (µs) | p99 (µs) |
| --- | ---: | ---: | ---: | ---: | --- | --- | --- | --- | --- |
| 3.1.1 | 1 | 1 | 64 | 14 | 1.83 → 1.83<br>-0.03% [-0.15, +0.02] | 26,801.1 → 25,885.0<br>-3.40% [-7.46, +0.48] | 49.2 → 48.0<br>-4.58% [-7.13, +1.00] | 133.9 → 131.7<br>-1.68% [-3.48, -0.83] | 4,466.8 → 3,658.0<br>-18.94% [-20.92, +3.12] |
| 5 | 1 | 1 | 64 | 14 | 1.83 → 1.83<br>+0.01% [-0.03, +0.18] | 29,020.0 → 29,220.6<br>+1.19% [-2.23, +3.74] | 51.3 → 52.2<br>+0.86% [-3.46, +4.27] | 137.5 → 135.2<br>+0.39% [-3.05, +1.97] | 4,074.3 → 3,680.8<br>+0.34% [-13.93, +4.79] |

## Focused in-process repeat

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 32 | 0 | 36 | 2,008 → 1,921<br>-3.64% [-4.67, -2.39] | 497.2 → 520.8<br>+3.79% [+2.49, +4.88] |

## TCP same-binary control

| MQTT | QoS | Batch | Bytes | Pairs | Delivery (kmsg/s) | CPU (ns/msg) |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| 3.1.1 | 0 | 32 | 0 | 12 | 693 → 642<br>-12.91% [-16.83, +4.29] | 1,087.8 → 696.8<br>-18.31% [-38.08, +2.70] |
| 5 | 2 | 32 | 0 | 12 | 174 → 181<br>+1.43% [-2.91, +9.43] | 4,552.6 → 4,581.8<br>+0.56% [-0.89, +1.76] |
