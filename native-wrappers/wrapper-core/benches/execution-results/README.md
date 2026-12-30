# Execution evidence

## Original TCP comparison and TLS smoke tests

Release builds on an Intel Core i5-13500H (16 logical CPUs), Linux 7.2.9
CachyOS/glibc 2.44, Rust 1.96.1, Python 3.14.7 and Mosquitto 2.1.2.
[Method, results and limits](../execution.md) describe the offered workload.
The source is the uncommitted TODO33 implementation based on commit
`ae468c150aca8b2a8445cffb0c641c81f60d31d7`; environment files preserve exact Rust
source and artifact SHA-256 values, tool versions and resource settings. Source
hashes describe the measured builds; later documentation-only edits do not
change their execution behavior.

- `workloads.csv`: 1,584 passing runs; three repetitions of both consumers,
  both protocols, 1/10/100/1,000 clients, three execution modes and QoS 0/1/2.
  Idle/reconnect are repeated only once per QoS matrix, since they do not publish.
- `resources.csv`: 672 passing runs; seven repetitions of idle and bounded
  busy-client workloads. C idle and all Python cases come from
  `execution-resources`; C busy-client cases come from `execution-bounded-hotspot`.
- `original-saturation.csv`: all 168 original C busy-client runs, including
  26 observer timeouts. This producer admitted untracked QoS 0 continuously;
  the final C producer instead bounds its outstanding work to eight tracked
  QoS 0 operations. These workloads are distinct and their percentiles must
  not be combined. The failure occurred in every execution mode and both protocols.
- `tls-smoke.csv`: eight passing TLS publish runs, dedicated/shared, both
  consumers and protocols. These are smoke tests, not a resource comparison.
- `raw.jsonl.gz`: all 2,432 original run records, including every individual
  latency sample and failure. Each line has `suite` and `record` fields;
  failing entries additionally preserve `consumer_stderr`. Suite names
  distinguish repeated case identifiers across the original and bounded runs.
- `*-environment.json`: original metadata for each suite. The bounded workload
  changes the C benchmark executable hash; the shared/shard Rust library hashes
  are identical across the three TCP suites. The TLS smoke uses the same selected
  C/Python libraries. The private shard artifact changes only the
  Tokio runtime builder as described in the method; no shard mode is shipped.

CSV percentiles are per run; comparison tables use their medians. Empty cells
mean unavailable measurements, including observations from failed cases, not
zero latency. Inspect a raw record with standard Python:

```python
import gzip
import json

with gzip.open("raw.jsonl.gz", "rt") as source:
    for line in source:
        entry = json.loads(line)
        print(entry["suite"], entry["record"]["case"], entry["record"]["status"])
```

These files cover the original Linux TCP comparison and separate TLS smoke runs
for both consumers and MQTT versions. The broker used for this dataset lacked
WebSocket listener support. [Later results](../execution.md) cover TCP CI on
macOS and Windows and the matched-endpoint Linux transport measurements.

## Linux WSS at 1,000 clients

The [WSS comparison](../execution.md#wss-at-1000-clients-on-linux) used release
artifacts built at `f142e2c` on the i5-13500H with CPUs 12–15 selected by
`taskset`. Each consumer ran both MQTT versions in both execution modes three
times, with 25 rounds per run. All 24 runs completed. The comparison includes
all samples, including startup retries and high-latency runs.

- [Environment](linux-wss-1000-environment.json) records the build, source hashes,
  tool versions and affinity. The executable path is relative to the repository root.
- [Per-run CSV](linux-wss-1000.csv) contains the output of `summarize_execution.py`.
- [Raw JSON Lines](linux-wss-1000.jsonl.gz) uses the same `suite` and `record`
  format as the original archive. Each record also includes `broker_connections`
  derived from the Mosquitto log. It counts distinct client IDs and TLS 1.3
  connections and lists IDs that connected more than once with their counts.

The original runner produced these records before the addition of `--require-all`.
Each record was checked for a passing status, 1,000 distinct expected client IDs,
25,000 completion samples and a completed teardown.

## Hosted WS and WSS comparison

[Run 52727614325](https://github.com/thehouseisonfire/rumqtt/actions/runs/52727614325)
used the release consumers built at `1db144f9`. The archived summaries below
preserve all 192 cases per platform, including resources, startup and teardown
times, throughput and latency distributions. Only line endings were normalized.

| Runner | Mosquitto | Per-run results | Build and host details |
| --- | --- | --- | --- |
| macOS 15.8.3 arm64 | 2.1.4 | [CSV](ws-wss-ci/macos.csv) | [JSON](ws-wss-ci/macos-environment.json) |
| Windows Server 2025 x64 | 2.1.2 | [CSV](ws-wss-ci/windows.csv) | [JSON](ws-wss-ci/windows-environment.json) |

[Run 52855679755](https://github.com/thehouseisonfire/rumqtt/actions/runs/52855679755)
used the same consumers at `5b292a09` with a pinned Linux broker. Its 192 Linux
and 192 Windows cases all passed. Keep the two Windows runs separate when
comparing medians.

| Runner | Mosquitto | Per-run results | Build and host details |
| --- | --- | --- | --- |
| Linux x64 | 2.1.4 | [CSV](ws-wss-ci/linux-52855679755.csv) | [JSON](ws-wss-ci/linux-52855679755-environment.json) |
| Windows x64 | 2.1.2 | [CSV](ws-wss-ci/windows-52855679755.csv) | [JSON](ws-wss-ci/windows-52855679755-environment.json) |

The Actions artifacts include per-case JSON and broker logs while GitHub
retains them. Regenerating each CSV with `summarize_execution.py` reproduced
the uploaded summary. Each case had one completion per client per round, and
the stored p99 matched the sorted raw samples. See the
[1,000-client comparison](../execution.md#hosted-ws-and-wss-comparison).
