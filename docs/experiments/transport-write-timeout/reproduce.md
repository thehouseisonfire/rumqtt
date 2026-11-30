# Reproduce the benchmark matrix

Use the [experimental branch](README.md) and a repository containing
`16e3e0e`. Linux, Python 3, Rust/Cargo, `taskset`, `unzip`, and Mosquitto
are required. The driver uses `/usr/sbin/mosquitto`. The recorded runs used
Rust 1.96.1, Mosquitto 2.1.2, and one Tokio worker. The exact environment,
build logs, and binary hashes are in the archive.

From the experimental checkout root, extract the evidence to a fresh
directory. Validating the extracted samples takes no benchmark execution.

```bash
repo="$(git rev-parse --show-toplevel)"
base_ref=16e3e0e4b626cebda4a9cb0c55a1721ef0eb75bc
run_dir="$(mktemp -d)"
unzip -q "$repo/docs/experiments/transport-write-timeout/evidence/pending-only-recheck.zip" -d "$run_dir"
cd "$run_dir"
python3 validate.py
```

To generate fresh samples, prepare both source trees from the same base and
apply the archived instrumentation to both. Apply the experimental patch to
the candidate only. Build with the repository's locked release profile.

```bash
mkdir base transport bin
for variant in base transport; do
    git -C "$repo" archive "$base_ref" | tar -x -C "$variant"
    (cd "$variant" && git apply ../benchmark-instrumentation.patch)
done
(cd transport && git apply ../transport.patch)

for variant in base transport; do
    cargo build --locked --release --manifest-path "$variant/Cargo.toml" \
        --target-dir "$run_dir/target-$variant" -p benchmarks --bin rumqtt-bench
    cp "$run_dir/target-$variant/release/rumqtt-bench" "bin/$variant"
done
bash build_tcp.sh
```

The driver pins client work to CPU 10 and the loopback broker to CPU 11.
Choose two distinct physical cores on other hosts using its `--cpu` and
`--broker-cpu` switches. The TCP harness enforces the fixed delivery and
completion counts. QoS 1 and 2 use the same 100-message broker in-flight
limit for both protocols and builds. A smoke run with the default
20-message limit dropped MQTT 3.1.1 QoS 2 deliveries in both builds and is
retained separately from the timed samples.

```bash
python3 -u matrix.py duplex duplex-main --pairs 12 --seed 651932
python3 -u matrix.py tcp tcp-main --pairs 12 --seed 978421
python3 -u matrix.py latency latency-main --pairs 10 --seed 519846
```

The confirmation selector uses the main results to choose cases for
independent repeats. Its selections are captured in `repeat-*.log`.
To repeat the exact archived case list on a different host, pass those
cases as `--scenario version,qos,batch,payload` arguments to `matrix.py`.
Throughput confirmations used `--scale 2`. `validate.py` checks the archived
case counts. New confirmation selections can differ.

```bash
python3 -u repeat.py duplex duplex-main 18 721287
python3 -u repeat.py tcp tcp-main 16 121887
python3 -u repeat.py latency latency-main 14 521465
python3 -u matrix.py duplex duplex-limit --pairs 36 --seed 119321 --scale 2 --scenario 4,0,32,0
ln -s base-tcp bin/same-tcp
python3 -u matrix.py tcp tcp-aa --pairs 12 --seed 81175 --candidate same --scenario 4,0,32,0 --scenario 5,2,32,0
```

Generate paired summaries from any one dataset or rebuild the full matrix.
The same-binary control has a separate candidate label.

```bash
python3 analyze.py --csv matrix.csv duplex-main.jsonl tcp-main.jsonl latency-main.jsonl \
    duplex-confirm.jsonl tcp-confirm.jsonl latency-confirm.jsonl duplex-limit.jsonl
python3 analyze.py --candidate same --csv tcp-aa.csv tcp-aa.jsonl
tail -n +2 tcp-aa.csv >> matrix.csv
python3 render.py matrix.csv report-intro.md > report.md
```
