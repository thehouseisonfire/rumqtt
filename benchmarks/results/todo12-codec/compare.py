"""Run paired TODO12 codec measurements and print a Markdown comparison."""

import argparse
import json
import os
import random
import statistics
import subprocess
from pathlib import Path

LONG_FILTER = "512-byte literal filter"
TEXT_PAYLOAD = "16-KiB text"
LARGE_TEXT_PAYLOAD = "2-MiB text"
TEXT_SIZES = {TEXT_PAYLOAD: 16384, LARGE_TEXT_PAYLOAD: 2097132}
PUBLISH_TOPICS = {f"{size}-byte PUBLISH topic": size for size in (16, 128)}
UNSUBSCRIBE = "UNSUBSCRIBE (16 filters)"
STANDALONE = {"v4": "SUBSCRIBE (32 4-KiB filters)", "v5": "PUBLISH properties (32 4-KiB values)"}
V4_SUBACK = "SUBACK (512 reasons)"
V5_SUBACK = "SUBACK (32 reasons)"
V5_UNSUBACK = "UNSUBACK (32 reasons)"
PUBACK_REASON_STRING = "PUBACK (256-byte Reason String)"
DISCONNECT_REASON_STRING = "DISCONNECT (256-byte Reason String)"
HANDSHAKE_PACKETS = {
    "CONNECT (properties and Will)": "connect-with-will",
    "CONNACK (capabilities)": "conn-ack-with-capabilities",
    "CONNACK (no properties)": "conn-ack",
}
LIMITED_PUBLISH = "64-byte PUBLISH (4 KiB limit)"
LIMITED_REPEATED = "repeated (4 KiB limit)"
OVERSIZED_SUBSCRIBE = "32 KiB filter (4 KiB limit, rejected)"
OVERSIZED_PUBLISH = "256 KiB User Properties (4 KiB limit, rejected)"
SIZE_LIMIT_CASES = {
    LIMITED_PUBLISH: ["--payload-size", "64"],
    LIMITED_REPEATED: ["--repeated"],
    OVERSIZED_SUBSCRIBE: ["--filter-size", "32768", "--reject-oversized"],
    OVERSIZED_PUBLISH: ["--control-packet", "publish-with-user-properties", "--reject-oversized"],
}
CONTROL_PACKETS = {
    "PINGREQ": "ping-req",
    "PINGRESP": "ping-resp",
    "PUBACK": "pub-ack",
    UNSUBSCRIBE: "unsubscribe",
    V4_SUBACK: "sub-ack",
    V5_SUBACK: "sub-ack",
    V5_UNSUBACK: "unsub-ack",
    PUBACK_REASON_STRING: "pub-ack-reason-string",
    DISCONNECT_REASON_STRING: "disconnect-reason-string",
    **HANDSHAKE_PACKETS,
}


def cases():
    for version in ("v4", "v5"):
        yield version, "standalone-decode", STANDALONE[version], 5000, False
        publish_header = 16 if version == "v4" else 17
        for mode in (
            "owned-decode",
            "owned-encode",
            "framed-decode",
            "framed-encode",
            "stream-decode",
            "stream-encode",
        ):
            for payload, iterations in (
                (None, 5000),
                ("repeated", 5000),
                (64, 200000),
                (16384, 5000),
                (2097151 - publish_header, 48),
                (2097152 - publish_header, 48),
            ):
                yield version, mode, payload, iterations, False
        yield version, "stream-decode", 16384, 5000, True
        yield version, "owned-encode-reused", LONG_FILTER, 600000, False
        for mode in ("owned-decode", "framed-decode", "standalone-decode"):
            yield version, mode, "PUBACK", 1000000, False
        for packet in ("PINGREQ", "PINGRESP"):
            yield version, "owned-decode", packet, 1000000, False
        yield version, "owned-decode", UNSUBSCRIBE, 100000, False
        yield version, "owned-encode-reused", UNSUBSCRIBE, 300000, False
        yield version, "owned-encode-reused", LIMITED_PUBLISH, 500000, False
        yield version, "owned-encode-reused", LIMITED_REPEATED, 100000, False
    yield "v4", "owned-encode-reused", OVERSIZED_SUBSCRIBE, 300000, False
    yield "v5", "owned-encode-reused", OVERSIZED_PUBLISH, 300000, False
    yield "v4", "owned-encode-reused", V4_SUBACK, 500000, False
    yield "v4", "owned-decode", V4_SUBACK, 150000, False
    for packet in (V5_SUBACK, V5_UNSUBACK):
        yield "v5", "owned-encode-reused", packet, 500000, False
        yield "v5", "owned-decode", packet, 200000, False
    for packet in (PUBACK_REASON_STRING, DISCONNECT_REASON_STRING):
        yield "v5", "owned-decode", packet, 100000, False
    yield "v5", "owned-encode-reused", "PUBACK", 1000000, False
    for packet in HANDSHAKE_PACKETS:
        yield "v5", "owned-encode-reused", packet, 1000000, False
    for topic in PUBLISH_TOPICS:
        yield "v5", "owned-encode-reused", topic, 1000000, False
    yield "v5", "owned-encode-reused", TEXT_PAYLOAD, 300000, False
    yield "v5", "stream-encode", TEXT_PAYLOAD, 5000, False
    for mode in ("owned-decode", "framed-decode", "stream-decode"):
        yield "v5", mode, TEXT_PAYLOAD, 5000, False
        yield "v5", mode, LARGE_TEXT_PAYLOAD, 48, False


def run(binary, case, sample):
    version, mode, payload, iterations, retain = case
    args = [binary, "--protocol", version, "--mode", mode, "--iterations", str(iterations), "--sample", str(sample)]
    if payload == "repeated":
        args.append("--repeated")
    elif payload == LONG_FILTER:
        args += ["--filter-size", "512"]
    elif payload in TEXT_SIZES:
        args += ["--payload-size", str(TEXT_SIZES[payload]), "--text-payload"]
    elif payload in PUBLISH_TOPICS:
        args += ["--payload-size", "3", "--topic-size", str(PUBLISH_TOPICS[payload])]
    elif payload in CONTROL_PACKETS:
        args += ["--control-packet", CONTROL_PACKETS[payload]]
    elif payload in SIZE_LIMIT_CASES:
        args += ["--outgoing-limit", "4096", *SIZE_LIMIT_CASES[payload]]
    elif payload is not None and mode != "standalone-decode":
        args += ["--payload-size", str(payload)]
    if retain:
        args.append("--retain")
    return json.loads(subprocess.check_output(args))


def interval(ratios):
    # Paired bootstrap of the median, with a fixed seed for reproducibility.
    randomizer = random.Random(12)
    medians = sorted(statistics.median(randomizer.choices(ratios, k=len(ratios))) for _ in range(5000))
    return medians[125], medians[4874]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("target", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cpu", type=int)
    parser.add_argument("--samples", type=int, default=12)
    parser.add_argument("--focused", action="store_true", help="run only the cases added by the follow-up review")
    parser.add_argument(
        "--check",
        action="store_true",
        help="fail on a repeatable slowdown above 5 percent or increased median allocation calls",
    )
    args = parser.parse_args()
    if args.cpu is not None:
        os.sched_setaffinity(0, {args.cpu})
    args.output.mkdir(parents=True, exist_ok=True)
    print(
        "| Protocol | Mode | Payload | Median baseline ns/op | Median target ns/op | Paired change (95% CI) | "
        "MiB/s baseline → target | Allocations/op baseline → target | Allocated bytes/op baseline → target | "
        "Peak bytes baseline → target | Retained bytes baseline → target |"
    )
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    failures = []
    with (
        (args.output / "baseline.jsonl").open("w") as base_file,
        (args.output / "target.jsonl").open("w") as target_file,
    ):
        for case in cases():
            version, mode, payload, _, retain = case
            if (
                args.focused
                and payload != LONG_FILTER
                and payload not in TEXT_SIZES
                and payload not in PUBLISH_TOPICS
                and payload not in CONTROL_PACKETS
                and payload not in SIZE_LIMIT_CASES
                and mode != "standalone-decode"
            ):
                continue
            paths = (args.baseline.resolve(), args.target.resolve())
            for binary in paths:
                run(binary, case, 0)
            samples = []
            for sample in range(1, args.samples + 1):
                order = (0, 1) if sample % 2 else (1, 0)
                pair = {index: run(paths[index], case, sample) for index in order}
                base_file.write(json.dumps(pair[0]) + "\n")
                target_file.write(json.dumps(pair[1]) + "\n")
                for field in ("operations", "wire_bytes"):
                    if pair[0][field] != pair[1][field]:
                        raise SystemExit(
                            f"Workload mismatch for {version} {mode}, {payload!r}, sample {sample}: "
                            f"baseline {field}={pair[0][field]}, candidate {field}={pair[1][field]}"
                        )
                samples.append((pair[0], pair[1]))
            baseline, target = zip(*samples, strict=True)
            metric = "ns_per_operation"
            old = statistics.median(row[metric] for row in baseline)
            new = statistics.median(row[metric] for row in target)
            ratios = [100 * (right[metric] / left[metric] - 1) for left, right in samples]
            lo, hi = interval(ratios)
            allocations = [
                statistics.median(row["allocation_calls"] / row["operations"] for row in rows)
                for rows in (baseline, target)
            ]
            throughput = [
                statistics.median(row["wire_bytes"] * 1e9 / row["elapsed_ns"] / (1024 * 1024) for row in rows)
                for rows in (baseline, target)
            ]
            allocated_bytes = [
                statistics.median(row["allocated_bytes"] / row["operations"] for row in rows)
                for rows in (baseline, target)
            ]
            peaks = [statistics.median(row["peak_live_bytes_delta"] for row in rows) for rows in (baseline, target)]
            retained = [statistics.median(row["retained_bytes"] for row in rows) for rows in (baseline, target)]
            label = "mixed" if payload is None else str(payload)
            data_rate = f"{throughput[0]:.2f} → {throughput[1]:.2f}" if throughput[0] else "—"
            if retain:
                label += " retained"
            if lo > 5 or allocations[1] > allocations[0]:
                failures.append(f"{version} {mode}, {label}")
            print(
                f"| {version} | {mode} | {label} | {old:.2f} | {new:.2f} | "
                f"{statistics.median(ratios):+.2f}% ({lo:+.2f}, {hi:+.2f}) | "
                f"{data_rate} | "
                f"{allocations[0]:.4f} → {allocations[1]:.4f} | "
                f"{allocated_bytes[0]:.4f} → {allocated_bytes[1]:.4f} | "
                f"{peaks[0]:,.0f} → {peaks[1]:,.0f} | "
                f"{retained[0]:,.0f} → {retained[1]:,.0f} |",
                flush=True,
            )
    if args.check and failures:
        raise SystemExit("TODO12 performance threshold exceeded for " + "; ".join(failures))


if __name__ == "__main__":
    main()
