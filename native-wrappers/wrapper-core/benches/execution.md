# Explicit shared execution measurements

Dedicated startup remains the default. C applications can explicitly construct
one multi-thread Tokio execution context and attach many clients. The selected
mode prioritizes many-client memory and thread savings; shared scheduling can
increase tail latency. It is not a hard latency service. No process-global
runtime, shard API, caller pump or foreign-reactor bridge is introduced.

## Ownership and architecture decision

Both placements run the same owned, `Send` driver future, protocol loops,
completion/event machinery and terminal guard. Dedicated placement owns a
current-thread runtime and driver thread. Shared placement owns one management
thread, configurable Tokio scheduler workers, and a configurable blocking pool.
Defaults are two workers, at most 32 blocking workers and capacity 1,024. Numeric
loopback addresses in the TCP matrix do not require DNS or deferred TLS workers;
other workloads can increase the measured thread count.

Capacity reservations and context lifecycle share one mutex. Accepted starts
commit before shutdown's administrative command; uncommitted starts reject
closing and return their reservation. Construction reservations prevent early
runtime teardown. Completed driver tasks release capacity only after tracked
auxiliary cleanup. Rejected blocking observations have a separate
`CompletionWaitOutcome::ObservationRejected` value: they do not complete or
cancel an operation and carry `InvalidState` without a delivery claim. Drivers
never retain the execution owner. Clients/closers and configurations do, avoiding
an intrinsic owner/task cycle.

The context has no task-to-owner reference cycle:

```mermaid
flowchart LR
    Config[Configuration] --> Owner[Context owner]
    Client[Client and closer] --> Owner
    Client --> Handle[Command handle]
    Owner --> Registry[Lifecycle and client registry]
    Registry --> Handle
    Driver[Driver task] --> Handle
    Manager[Management thread and runtime] --> Registry
```

Shutdown requests immediate client cleanup. Drivers reconcile their active
operations and publish terminal outcomes before observers can report teardown.
Per-client join includes tracked deferred TLS work; context join additionally
waits for runtime blocking work, scheduler workers and management-thread join.
Timeout ends only observation. Untracked runtime blocking work (including DNS)
can outlive a client outcome but cannot outlive successful context join.
Management failure reconciles cancelled tasks and remains an error on repeated
joins. Final-owner release requests cleanup without blocking, so explicit join
is required to prove quiescence. Host-retained owners still require release
before code unloading, regardless of context quiescence.

Ready MQTT and control paths yield cooperatively. Synchronous host callbacks
and destructors must return promptly; native deadlines cannot preempt them.
Shared tasks can migrate between workers. Blocking waits for any native client,
completion or context are rejected in callbacks and on context workers. Polling
and asynchronous/nonblocking work remain available.

The private shard comparator uses two current-thread runtimes, assigns clients
round-robin and retains the same driver, context lifecycle and callbacks. It is
built by replacing only `Builder::new_multi_thread().worker_threads(...)` with
`Builder::new_current_thread()` in `src/execution.rs`, copying the release
libraries to a separate directory, and restoring the source. The benchmark's
`shards` label requires this separate artifact; it never selects a shard
implementation in a production library. Each private context has its own
blocking pool, so its aggregate ceiling is 64 workers versus 32 for the selected
context; numeric-loopback TCP cases do not activate either pool. No alternate
production implementation
or public shard setting remains.

## Measurement method

`execution.c` is a real dynamically linked C consumer. `execution_python.py`
uses the existing public asyncio client operations with a private execution
selection hook compiled only by Python's `benchmark-testing` feature. Standard
Python wheels do not gain a shared-execution API. All profiles are built before
measuring; each run has a fresh consumer process and fresh Mosquitto broker.
Execution order rotates across repetitions. Resource snapshots use `psutil`;
raw JSON preserves run labels, binary/library/source hashes, environment,
failures and samples.

The Python consumer drains each client's events during startup and waits for
both `connect()` and its initial Connected event. Each client has a 15-second
startup deadline. Failed startups record the client ID, the number of failed
attempts observed, and the first and last attempt errors when available. The
matrix also samples the consumer's resources if it is still running.

The matrix supports both MQTT versions, 1/10/100/1,000 clients, QoS 0/1/2 and:

- `idle`: connected clients, a 200 ms resource-sampling interval, and 200 ms work;
- `publish`: one tracked 64-byte publication per client per round, all admitted
  before the round's completions are collected;
- `incoming`: all clients subscribe, one publisher broadcasts once per round,
  and all client event queues are consumed before the next round;
- `periodic`: the publish workload with 100 ms between rounds;
- `hotspot`: up to eight outstanding additional QoS 0 publications on client
  zero while all clients execute the publish workload; C uses tracked batches
  and asyncio uses eight public-publish producers. Admission samples include
  capacity retries. This bounds offered work rather than prescribing a fixed rate;
- `reconnect`: broker stop/restart followed by observing every client's next
  Connected event;
- `reconnect-peer`: C-only TCP workload with QoS 1. A healthy client on a separate
  numeric-address broker shares the tested execution context in shared mode.
  Its host thread issues one tracked publish at a time, sleeping 1 ms between
  completions. The other clients reconnect on a fixed 20 ms cadence during a
  controlled broker outage. The peer keeps publishing through broker shutdown.
  The runner uses the publish start timestamps to exclude samples started before
  it confirmed broker exit from the burst distribution. It also waits for two
  new peer completions while the broker is offline before restarting it. With
  one publish in flight, at least one of those completions came from a publish
  initiated during the outage.

This is loopback wrapper/application observation, not isolated MQTT maximum
throughput. Sequential startup includes broker connection and subscription
work; context construction precedes that timer in all profiles. C admission
samples measure only the tracked C admission call. Completion/event samples
include round-robin host observation delay. Python public publish combines
admission and completion, so Python has no separate admission samples. Python's
5 ms asyncio probe records wake delay during measured work; workloads finishing
before its first tick can have no loop-delay samples. Reconnect timing starts
after broker restart, at the consumer barrier. The C `reconnect` workload gives
the group 30 seconds to converge, allowing multiple connect attempts during a
restart burst. Process CPU snapshots provide an idle delta and a combined
work/teardown delta. The latter includes printing the result. The 200 ms idle
interval and process CPU-time resolution limit small
CPU comparisons. Allocator-retained memory after teardown is not a leak test.

Successful context join and a separate repeated-creation native test verify
thread teardown. The runner records startup failures as `failed` or
`resource_limit` and preserves the original error. The latter classification
uses the error message and needs review. By default a resource limit allows a
partial comparison. Use `--require-all` to fail the matrix if any case hits
a resource limit. Broker, traffic and teardown errors always fail the matrix. The
`publish` scenario also checks for one completion per client per round.

TCP, Rustls TLS, WS and WSS can be selected with `--transports`; Mosquitto must
support the requested listener. The default listener and client dial address are
both `127.0.0.1` for every transport. The TLS fixture includes the listener IP
in its certificate, so TLS and WSS validate the same endpoint without a hostname
lookup. An unavailable listener is recorded as a failed case.

To measure DNS work separately over TCP, run a pair with the broker bound to
`--listen-address ::1`. Use the default numeric dial address in one run and
`--dial-host localhost` in the other. Check `resolved_addresses` in the environment
report to confirm that `::1` is the first address on the measurement host. This
keeps the connected endpoint and address family the same across the pair. The
idle snapshots record total threads and, on Linux, their names. The extra threads
in the hostname run measure workers retained after DNS startup. The workload
uses sequential startup. Peak blocking-pool concurrency and saturation require
a concurrent workload.

## Reproduction

Run these commands from the repository root with Python 3.12+, `psutil`,
CMake, a C compiler and Mosquitto installed. The TLS fixture uses the
`openssl` command for TLS and WSS.

```sh
cargo build --manifest-path native-wrappers/Cargo.toml --locked --release -p rumqttc-c-next
cargo rustc --manifest-path native-wrappers/Cargo.toml --locked --release \
  -p rumqttc-python-next --lib --features benchmark-testing,pyo3/extension-module
cmake -S native-wrappers/c/tests/native -B native-wrappers/target/execution-release \
  -DCMAKE_BUILD_TYPE=Release -DRUMQTTC_LIBRARY_DIR="$PWD/native-wrappers/target/release"
cmake --build native-wrappers/target/execution-release --config Release \
  --target rumqttc-native-execution-benchmark
python3 native-wrappers/wrapper-core/benches/execution_matrix.py \
  --binary native-wrappers/target/execution-release/rumqttc-native-execution-benchmark \
  --c-library native-wrappers/target/release/librumqttc.so \
  --python-library native-wrappers/target/release/librumqttc_python.so \
  --repetitions 7 --rounds 10 \
  --output native-wrappers/target/execution-measurements
```

On macOS use `.dylib` and append `-- -C link-arg=-undefined -C link-arg=dynamic_lookup`
to the Python build. Windows uses `Release/...exe`, `rumqttc.dll` and `rumqttc_python.dll`.
`--shards-binary`/`--shards-python-library` add the private comparator described
above, built separately and copied before restoring/rebuilding the selected
source. The normal command compares only dedicated and selected shared mode.
Produce a portable per-run CSV without pooling percentile samples:

```sh
python3 native-wrappers/wrapper-core/benches/summarize_execution.py \
  native-wrappers/target/execution-measurements \
  native-wrappers/target/execution-measurements.csv
```

Reported percentile comparisons use medians of per-run percentiles, rather than
pooled packet percentiles. CSV retains individual-run rates, percentiles,
maximum latency, startup/teardown timings and resource snapshots.

### CI profiles

Routine native-wrapper CI calls [Native execution benchmarks](../../../.github/workflows/native-execution.yml)
for one TCP repetition on Linux, macOS and Windows. Use **Actions → Native execution
benchmarks → Run workflow** for the full WS/WSS comparison. It runs 192 cases per
platform across both consumers, both MQTT versions, both execution modes, two
transports, four client counts and three repetitions. Each case uses 25 rounds
of tracked QoS 1 publishes against a fresh broker at `127.0.0.1`.

Each `execution-measurements-<OS>` artifact includes the environment, per-case
JSON and logs, and a `summary.csv` of individual runs. Failed jobs retain the
available evidence. Check for 192 passing rows before comparing the medians.

## Results

The [checked-in evidence](execution-results/README.md) contains per-run CSVs,
compressed raw samples and exact environment/artifact/source hashes. Release
builds ran on an Intel Core i5-13500H with 16 logical CPUs, Linux 7.2.9
CachyOS/glibc 2.44, Rust 1.96.1, Python 3.14.7 and Mosquitto 2.1.2. No build or
other benchmark ran alongside the measurements. Both MQTT versions and every
client count started successfully in all modes.

All 1,584 full-matrix runs passed: three interleaved repetitions, three publish
rounds, both consumers, both protocols, QoS 0/1/2 and idle/publish/incoming/
periodic/reconnect workloads. The final resource/busy-client comparison has
672 passing runs with seven repetitions and three publish rounds. Rates describe
this short offered workload; they do not estimate saturation throughput.

### Resources and selection

Median idle C resident memory in MiB over seven runs:

| Clients | Protocol | Dedicated | Shared, two workers | Private two-shard comparator |
| ---: | :--- | ---: | ---: | ---: |
| 1 | 3.1.1 | 5.89 | 6.23 | 6.00 |
| 1 | 5 | 6.11 | 6.43 | 6.20 |
| 10 | 3.1.1 | 7.06 | 6.86 | 6.67 |
| 10 | 5 | 7.58 | 7.25 | 7.07 |
| 100 | 3.1.1 | 18.13 | 13.02 | 12.80 |
| 100 | 5 | 21.60 | 15.67 | 15.43 |
| 1,000 | 3.1.1 | 128.70 | 74.62 | 74.25 |
| 1,000 | 5 | 161.42 | 99.31 | 98.93 |

At 1,000 C clients, shared execution saves 42.0%/38.5% resident memory for
3.1.1/5 and reduces process threads from 1,001 to four. Median virtual memory
falls from 3,020/3,073 MiB to 229/282 MiB. The private comparator has three
threads and 163/216 MiB virtual memory; its resident-memory advantage over the
selected runtime is only about 0.4 MiB. Virtual memory includes allocator arenas,
thread stacks and mapping reservations; it does not measure stack use alone.
From 100 to 1,000 clients, incremental resident memory per additional C client
is 125.8/159.1 KiB dedicated versus 70.1/95.2 KiB shared.

The actual asyncio consumer corroborates the resource benefit: at 1,000 clients,
median resident memory falls from 154.70/187.96 MiB to 99.73/124.51 MiB and
threads from 1,019 to 22. Host interpreter/executor threads remain present.
After teardown every C idle run returns to one thread and every Python idle
run to 20 host threads. The native lifecycle fixture also repeatedly creates,
shuts down and joins contexts and verifies the original process thread count.
The 200 ms idle CPU delta has median zero in all 1,000-client profiles; timer
length and CPU accounting resolution prevent a meaningful CPU-efficiency claim.
CSV preserves combined active-work/teardown CPU deltas without attributing them
solely to MQTT work.

Select one explicitly owned multi-thread context with two default workers.
It removes the many-client thread cost while Tokio can schedule drivers across
workers without permanent client assignment. The shard comparator has a small
resource advantage and wins some latency/rate cases, but does not consistently
outperform the selected runtime. Its fixed assignment and another runtime
architecture are not justified by these results. Dedicated execution remains
the default: the shared runtime has about 0.3 MiB and two additional process
threads of overhead for a single C client, and its scheduling changes latency.
Worker and blocking-pool limits remain explicitly configurable.

### Latency, offered rates and teardown

At 1,000 C clients, median per-run completion p99 in ms, three repetitions:

| Protocol | QoS | Dedicated | Shared | Private shards |
| :--- | ---: | ---: | ---: | ---: |
| 3.1.1 | 0 | 4.20 | 4.75 | 5.96 |
| 3.1.1 | 1 | 5.47 | 7.16 | 9.45 |
| 3.1.1 | 2 | 11.07 | 13.21 | 12.83 |
| 5 | 0 | 4.87 | 5.97 | 4.84 |
| 5 | 1 | 5.58 | 8.62 | 6.89 |
| 5 | 2 | 11.80 | 16.83 | 12.19 |

The resource benefit comes with C completion-tail regressions in this workload.
At 100 clients, QoS 1 completion p99 also increases from 0.65/0.87 ms to
1.06/1.34 ms. At 1,000 clients the median observed QoS 0 completion rate falls
from 255k/221k per second to 168k/139k, while QoS 1 is 113k/106k dedicated versus
113k/100k shared, and QoS 2 is 69k/63k versus 72k/61k. These application-observed
rates include admission and sequential host collection, and are not isolated
scheduler or broker throughput. Full CSVs preserve admission and event
percentiles, rates, maximums, startup and teardown for each run.

Python's host scheduling and combined public-publish milestone differ from the
C measurement. At 1,000 clients, QoS 1 completion p99 is 40.06/39.12 ms dedicated
versus 41.34/39.76 ms shared. Incoming-event p99 improves from 80.90 to 68.54 ms
for 3.1.1 but regresses from 66.18 to 80.94 ms for MQTT 5. The private comparator
wins Python QoS 1/2 publish rates, while shared wins QoS 0. These short runs
support reporting the tradeoff, not claiming a general latency winner.

The bounded busy-client workload measures peer completion under additional
traffic. At 1,000 clients, seven-run median p99 and worst observed completion
in ms are:

| Consumer/protocol | Dedicated p99 / max | Shared p99 / max | Private shards p99 / max |
| :--- | ---: | ---: | ---: |
| C / 3.1.1 | 6.84 / 10.15 | 10.17 / 13.16 | 9.05 / 12.33 |
| C / 5 | 8.59 / 10.81 | 11.77 / 12.76 | 10.08 / 15.28 |
| Python / 3.1.1 | 36.72 / 57.50 | 42.15 / 67.82 | 37.27 / 65.35 |
| Python / 5 | 45.43 / 64.69 | 42.52 / 63.18 | 45.04 / 66.36 |

All clients progress and teardown succeeds in these bounded runs. Median Python
loop-delay p99 under this workload is 8.71/10.46 ms dedicated and 6.62/8.39 ms
shared. The additional producer achieves different rates between placements;
raw `busy_admitted` counts preserve that difference. These are neither a
constant-load comparison nor a hard fairness bound. Deterministic tests
separately verify peer MQTT progress during control floods, immediately-ready
reconnect callbacks, driver panic and single-worker operation.

The original C busy producer continuously admitted untracked QoS 0 traffic.
26 of its 168 runs timed out observing QoS 1 completions, across every mode
and both protocols. The original cases and stderr are retained in
[original-saturation.csv](execution-results/original-saturation.csv) and raw
records. The final workload bounds outstanding busy work to eight operations,
matching the asyncio workload's concurrency. Passing bounded workloads do not
establish progress deadlines under an unbounded offered stream.

For the full matrix at 1,000 clients, median C reconnect convergence after broker
restart is 2,549/3,073 ms dedicated, 119/113 ms shared and 131/133 ms private
shards. Python observes 8,509/7,946 ms, 861/720 ms and 793/672 ms respectively.
Broker restart timing and host observation affect these figures. Median C idle
startup is 1,344/1,350 ms dedicated versus 1,273/1,290 ms shared; median teardown
is 52.5/54.9 ms versus 15.1/16.9 ms. Every successful final run joins within
its deadline; the maximum full-matrix teardown is 99.9 ms across all modes.
These timers exclude independent host-retained owners, which must still be
released before unloading.

### Evidence limits and platform status

Seven-run resource medians and three-run workload medians do not establish
production capacity or stable extreme tails. One-client publish runs contain
only three samples, so their nominal p99 is not a credible tail estimate.
The synthetic incoming workload exhibits loopback TCP batching/delayed-ACK
latencies around 40 ms at small client counts. Poll-to-poll scheduler latency,
stack high-water marks and production channel-depth distributions are not
measured by this harness; the progress tests and resource measurements are
separate evidence. No hard callback or scheduler deadline is promised.

Rust behavioral suites pass in dedicated and shared placement, including the
composed TLS/native-TLS/WebSocket/proxy/ordered-shutdown/tracing profile, with
real C ownership and unloading tests. Real C/asyncio TLS smoke runs passed for
both protocols. The broker used for those early runs lacked WebSocket listener
support. The matched-endpoint measurements below use a WebSocket-enabled build.

The [December 13, 2026 execution jobs](https://github.com/thehouseisonfire/rumqtt/actions/runs/49154851529)
passed on Linux, macOS, and Windows at `148e0661`. Each job ran release C and
asyncio consumers with dedicated and shared execution over TCP, using both MQTT
versions, 1/10/100/1,000 clients, and the six workload scenarios. The
`execution-measurements-*` artifacts contain raw samples from one repetition
and five rounds per case. The multi-repetition Linux results and private shard
comparison above provide the evidence used for the architecture decision.
The [WebSocket comparison](#hosted-ws-and-wss-comparison) adds the matched
transport runs tracked by [TODO33](../../../todos/TODO33.md#verification-and-completion).

Local validation also passed workspace Rust tests, all 19 wrapper-core feature
profiles, the shared composed-feature suite, strict workspace Clippy, native
header/export checks, formatting, Ruff and workflow validation. The final CTest
run has 65 passes and one feature-disabled ordered-shutdown example skip.
Representative reproduction commands:

```sh
cargo test --manifest-path native-wrappers/Cargo.toml --locked --workspace
RUMQTTC_TEST_EXECUTION=shared cargo test --manifest-path native-wrappers/Cargo.toml \
  -p rumqttc-wrapper-core-next \
  --features tls12,use-native-tls,websocket,proxy,ordered-shutdown,tracing-log-compat
cargo hack test --manifest-path native-wrappers/Cargo.toml --each-feature \
  --exclude-all-features -p rumqttc-wrapper-core-next
native-wrappers/c/tests/abi/check.sh ffi-header
native-wrappers/c/tests/abi/check.sh exports
ctest --test-dir native-wrappers/target/rumqttc-c-native --output-on-failure
```

## Matched-endpoint Linux measurements

Release C and asyncio consumers ran MQTT 3.1.1 and MQTT 5 with 25 rounds of
tracked QoS 1 publishes per run and three runs per case. The runner and its
children were pinned to CPUs 12–15 on Linux x86-64. The broker was Mosquitto
2.1.2. All 216 TCP/WS/WSS cases at 1, 10, and 100 clients and all 48 TCP/WS cases
at 1,000 clients passed. The broker and clients used `127.0.0.1`. Earlier
WebSocket runs used `localhost` against an IPv4-only listener and include
address-family fallback in their startup times.

At 100 clients the C process retained 101 threads with dedicated execution and
4 with shared execution for all three transports. The asyncio process retained
108 and 11 threads, respectively. The rows below show medians of the three runs.
Each cell lists dedicated/shared. Rates are thousands of observed completions
per second and p99 values are milliseconds.

| Consumer | Transport | MQTT 3.1.1 rate | MQTT 5 rate | MQTT 3.1.1 p99 | MQTT 5 p99 |
| --- | --- | ---: | ---: | ---: | ---: |
| C | TCP | 57.3 / 74.1 | 58.1 / 67.5 | 2.86 / 1.52 | 2.44 / 1.72 |
| C | WS | 28.3 / 35.0 | 31.0 / 33.2 | 4.29 / 3.06 | 4.61 / 3.14 |
| C | WSS | 29.4 / 33.1 | 25.8 / 27.9 | 3.98 / 3.25 | 4.53 / 4.11 |
| asyncio | TCP | 12.8 / 12.5 | 12.1 / 12.5 | 6.99 / 6.68 | 7.30 / 6.83 |
| asyncio | WS | 11.3 / 11.9 | 11.3 / 11.3 | 7.90 / 7.28 | 8.03 / 7.70 |
| asyncio | WSS | 10.7 / 11.7 | 11.0 / 11.2 | 9.02 / 7.66 | 8.87 / 7.79 |

At 100 clients, the C WS startup medians were 36–66 ms. WSS took 4.46–4.50 s
across the same execution modes and MQTT versions, with TLS connections started
in sequence. At that count, shared WSS saved 8.6–9.5 MiB of idle RSS in C and
8.7–9.7 MiB in asyncio. These are end-to-end observations on this host.

At 1,000 clients over WS, shared execution reduced the C thread count from
1,001 to 4 and asyncio's from 1,008 to 11. It saved 59–65 MiB of idle RSS in
C and 60–66 MiB in asyncio. C's WS completion p99 rose from 30.99 to 36.52 ms
for MQTT 3.1.1 and from 32.86 to 34.09 ms for MQTT 5. Its rates changed from
28.6 to 27.6 and from 26.9 to 27.6 thousand completions/s, respectively.
Asyncio's WS p99 fell from 75.97 to 69.55 ms for MQTT 3.1.1 and from 79.65 to
69.92 ms for MQTT 5.

### WSS at 1,000 clients on Linux

All 24 [release runs](execution-results/linux-wss-1000.csv) passed, including
teardown. Each run connected 1,000 distinct clients and recorded 25,000 QoS 1
completions. This follow-up used the same numeric endpoint, CPU affinity and
publish workload as the earlier transport runs, with Mosquitto 2.1.4 and a newer
client build. Compare the two modes within this run series. The WS and WSS
results at 1,000 clients come from different builds.

Values are medians of three runs. RSS and thread counts describe the idle
consumer process. Rate is thousands of observed completions per second.

| Consumer | MQTT | Execution | Threads | RSS (MiB) | Rate | p99 (ms) | Teardown (ms) |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| C | 3.1.1 | Dedicated | 1,001 | 326.6 | 25.8 | 32.33 | 106.5 |
| C | 3.1.1 | Shared | 4 | 237.4 | 26.3 | 36.53 | 34.8 |
| C | 5 | Dedicated | 1,001 | 350.8 | 25.6 | 30.16 | 105.3 |
| C | 5 | Shared | 4 | 253.7 | 26.2 | 35.80 | 36.7 |
| asyncio | 3.1.1 | Dedicated | 1,008 | 352.0 | 10.3 | 82.39 | 100.9 |
| asyncio | 3.1.1 | Shared | 11 | 265.3 | 11.9 | 69.68 | 83.0 |
| asyncio | 5 | Dedicated | 1,008 | 376.2 | 10.3 | 80.75 | 101.8 |
| asyncio | 5 | Shared | 11 | 278.6 | 12.0 | 70.88 | 85.3 |

Shared execution saved 87–98 MiB of idle RSS and shortened median teardown in
all four comparisons. Every process returned to one thread in C or eight in
asyncio after teardown. Median p99 improved in asyncio but increased in C.
The three shared C MQTT 5 runs had p99 values of 80.94, 35.80 and 35.45 ms.
This spread matters for applications sensitive to tail latency.

Sequential startup took a median of 44.1 s in C and 45.0 s in asyncio for
each mode and protocol. One shared asyncio MQTT 3.1.1 run took 74.1 s.
The broker recorded a second connection for three client IDs during startup.
The [raw results](execution-results/README.md#linux-wss-at-1000-clients)
include that run.

### Hosted WS and WSS comparison

The [December 30 benchmark run](https://github.com/thehouseisonfire/rumqtt/actions/runs/52727614325)
used the full [WS/WSS profile](#ci-profiles) at `1db144f9`. All 192 cases on
each of macOS and Windows passed, including 1,333,200 completions per platform.
The [per-run CSVs and environment reports](execution-results/README.md#hosted-ws-and-wss-comparison)
cover every client count. The hosts and broker versions differed. Compare
execution modes within each platform and transport.

At 1,000 clients, shared execution reduced idle thread counts by 997 for
both consumers on both platforms. Counts fell from 1,001 to 4 in C and
1,007 to 10 in asyncio on macOS. They fell from 1,005 to 8 in C and 1,012
to 15 in asyncio on Windows. After teardown the respective processes had
1 and 7 threads on macOS and 5 and 12 threads on Windows in both modes.

Each cell below shows dedicated / shared medians of three 1,000-client runs.
RSS is measured at idle. Rate is thousands of observed completions per second.

| OS | Client | MQTT | Transport | RSS (MiB) | Rate | p99 (ms) | Teardown (ms) |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: |
| macOS | C | 3.1.1 | WS | 291.9 / 231.1 | 25.2 / 42.4 | 41.34 / 38.59 | 134.9 / 35.3 |
| macOS | C | 3.1.1 | WSS | 350.8 / 255.5 | 20.4 / 38.7 | 63.99 / 38.02 | 159.8 / 42.0 |
| macOS | C | 5 | WS | 327.4 / 247.4 | 25.1 / 45.8 | 47.17 / 26.48 | 178.5 / 32.7 |
| macOS | C | 5 | WSS | 370.0 / 272.6 | 22.1 / 39.6 | 47.80 / 35.40 | 189.3 / 43.0 |
| macOS | asyncio | 3.1.1 | WS | 320.5 / 257.2 | 10.4 / 18.9 | 99.36 / 50.93 | 107.9 / 68.0 |
| macOS | asyncio | 3.1.1 | WSS | 378.1 / 281.3 | 10.1 / 15.3 | 92.47 / 69.02 | 89.8 / 80.2 |
| macOS | asyncio | 5 | WS | 352.6 / 273.8 | 11.9 / 18.4 | 90.12 / 55.89 | 95.5 / 64.4 |
| macOS | asyncio | 5 | WSS | 394.3 / 298.3 | 11.5 / 14.5 | 92.52 / 67.25 | 89.2 / 83.8 |
| Windows | C | 3.1.1 | WS | 308.9 / 221.8 | 16.4 / 25.7 | 53.69 / 38.41 | 273.9 / 86.6 |
| Windows | C | 3.1.1 | WSS | 359.1 / 247.0 | 13.6 / 20.6 | 69.18 / 72.65 | 271.3 / 115.9 |
| Windows | C | 5 | WS | 345.8 / 247.2 | 15.5 / 23.4 | 62.76 / 48.63 | 268.5 / 97.2 |
| Windows | C | 5 | WSS | 395.9 / 272.6 | 14.8 / 23.0 | 58.84 / 43.13 | 288.8 / 111.4 |
| Windows | asyncio | 3.1.1 | WS | 333.9 / 245.5 | 5.8 / 6.6 | 193.57 / 143.86 | 267.5 / 175.8 |
| Windows | asyncio | 3.1.1 | WSS | 384.3 / 271.4 | 5.8 / 6.5 | 166.76 / 144.44 | 237.8 / 189.4 |
| Windows | asyncio | 5 | WS | 370.0 / 271.5 | 5.7 / 6.6 | 163.61 / 141.93 | 223.8 / 179.7 |
| Windows | asyncio | 5 | WSS | 421.9 / 296.6 | 5.6 / 6.7 | 167.66 / 145.97 | 257.3 / 206.6 |

Shared execution reduced median idle RSS and teardown time and increased
median completion rates in all 16 comparisons on macOS and Windows. Median
completion p99 fell in 15 of the 16. On Windows, C over WSS with MQTT 3.1.1
had a higher p99 despite the rate increasing from 13.6 to 20.6 thousand
completions per second. The local Linux WSS measurements also show that
resource savings can come with higher tail latency.

### Hosted Linux and Windows follow-up

The first Ubuntu job timed out with Mosquitto 2.0.22 and libwebsockets.
The 1,000-client WSS cases hit the 120-second startup limit. The manual
Linux profile now builds Mosquitto 2.1.4 with built-in WebSockets. Routine
TCP jobs still use the distribution package.

[Run 52855679755](https://github.com/thehouseisonfire/rumqtt/actions/runs/52855679755)
completed all 192 cases on each of Linux and Windows, with 2,666,400 QoS 1
completions in total. At 1,000 clients, shared execution saved 997 idle
threads in all 16 comparisons and reduced median idle RSS by 60–125 MiB.
Median throughput increased and teardown time fell in all 16. Median p99
fell in 15 comparisons. Linux C over WS with MQTT 5 moved from 38.19 to
38.98 ms. The Windows C MQTT 3.1.1 WSS result changed direction between
runs, illustrating the variability of tail latency on hosted runners.

### DNS and retained blocking workers

Another 96 release runs used TCP on `::1`, with 10 and 100 clients, both MQTT
versions, and three repetitions per case. The hostname profile resolved
`localhost` to `::1` first on this host. Each table cell gives the idle thread
count for numeric dialing, followed by the count for hostname dialing. The
counts were the same across both MQTT versions and all repetitions.

| Consumer | Clients | Dedicated | Shared |
| --- | ---: | ---: | ---: |
| C | 10 | 11 → 21 | 4 → 5 |
| C | 100 | 101 → 201 | 4 → 5 |
| asyncio | 10 | 18 → 28 | 11 → 12 |
| asyncio | 100 | 108 → 208 | 11 → 12 |

The Linux thread names show one retained DNS worker per dedicated runtime and
one extra thread in the shared runtime. At 100 clients, the hostname profile
added 20–30 ms to C startup and 27–39 ms to asyncio startup, across both modes
and protocols. The reconnect workload below measures how many workers the
pool creates when clients resolve addresses concurrently.

To reproduce the Linux transport runs, replace the runner's round and repetition
options above with `--qos 1 --scenarios publish --rounds 25 --repetitions 3 --require-all`.
Use `--counts 1 10 100 --transports tcp ws wss` for the three transports.
At 1,000 clients, use `--counts 1000 --transports tcp ws` for the original
comparison and `--counts 1000 --transports wss` for the follow-up.
For the DNS pair, use `--counts 10 100 --transports tcp
--listen-address ::1` and run once with `--dial-host localhost` and once with the
default numeric address. Give each profile its own `--output` directory.

### Concurrent DNS during a reconnect burst

The release C consumer ran 80 Linux cases at 100 and 500 reconnecting clients,
with both MQTT versions and five repetitions of each placement and dial
profile. Both profiles connected to a broker bound to `::1`. The numeric
profile used `::1` directly, and the hostname profile resolved `localhost` to
`::1` first. The healthy peer always used numeric `::1` on a separate broker.

The peer sampled a 250 ms baseline, then kept publishing while the main broker
was offline for at least 250 ms and while clients reconnected. The runner
observed the peer's two outage completions in every case within 34.02 ms of
confirmed broker exit. Between 1 and 20 samples per run began before the runner
confirmed broker exit and were excluded from burst p99. Convergence runs from
launching the replacement broker to observing all reconnections. Peak process
threads come from 5 ms samples, with additional snapshots immediately before
the outage and before teardown.

Medians are across five runs. Each cell gives numeric/hostname results.
Convergence and peer p99 are in milliseconds.

| Clients | MQTT | Placement | Peak process threads | Convergence | Peer burst p99 |
| ---: | --- | --- | ---: | ---: | ---: |
| 100 | 3.1.1 | Dedicated | 103 / 203 | 23.7 / 31.3 | 0.25 / 1.96 |
| 100 | 3.1.1 | Shared | 5 / 37 | 23.6 / 22.0 | 0.62 / 0.38 |
| 100 | 5 | Dedicated | 103 / 203 | 23.5 / 22.5 | 0.24 / 0.36 |
| 100 | 5 | Shared | 5 / 37 | 23.1 / 25.2 | 0.55 / 0.46 |
| 500 | 3.1.1 | Dedicated | 503 / 1,003 | 30.0 / 37.2 | 0.19 / 0.16 |
| 500 | 3.1.1 | Shared | 5 / 37 | 27.0 / 39.5 | 1.31 / 0.60 |
| 500 | 5 | Dedicated | 503 / 1,003 | 1,026.5 / 31.3 | 0.27 / 0.18 |
| 500 | 5 | Shared | 5 / 37 | 26.1 / 44.7 | 1.06 / 0.57 |

The shared hostname runs went from one retained blocking worker at startup to
32 during the burst. Linux thread names before teardown corroborate that count.
Dedicated hostname runs retained one blocking worker per reconnecting client.
At 500 clients, five of the ten dedicated numeric runs took just over one
second to converge, including three of the five MQTT 5 runs. The healthy peer
had higher median burst p99 in shared mode for both dial profiles at 500
clients. The numbers describe this local resolver and broker workload.
Deferred TLS and remote resolver delays remain separate workloads.

To reproduce this workload, use `--consumers c --qos 1 --scenarios reconnect-peer
--listen-address ::1 --counts 100 500 --repetitions 5` with the runner command
above. Run once with the default numeric address and once with
`--dial-host localhost`, with separate output directories.
