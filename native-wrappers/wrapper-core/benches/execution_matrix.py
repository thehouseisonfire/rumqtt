"""Interleaved, fresh-process C/Python execution measurements against Mosquitto.

Requires psutil. Builds/installation are explicit; this runner never edits sources.
Every case records resource snapshots and raw observation latencies in JSON.
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import importlib.util
import ipaddress
import itertools
import json
import os
import platform
import queue
import shutil
import socket
import subprocess
import sys
import sysconfig
import tempfile
import threading
import time
from bisect import bisect_left
from collections import Counter
from contextlib import suppress
from pathlib import Path
from typing import Any

import psutil

WORKSPACE = Path(__file__).resolve().parents[2]
PEER_BASELINE_SECONDS = 0.25
RECONNECT_OUTAGE_SECONDS = 0.25
THREAD_SAMPLE_SECONDS = 0.005


def benchmark_clock_ns() -> int:
    # Match execution.c's clock so broker exit and publish starts are comparable.
    if sys.platform == "win32":
        return time.monotonic_ns()  # QueryPerformanceCounter
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def snapshot(process: psutil.Process) -> dict:
    memory = process.memory_info()
    cpu = process.cpu_times()
    return {
        "rss_bytes": memory.rss,
        "virtual_bytes": memory.vms,
        "threads": process.num_threads(),
        "cpu_seconds": cpu.user + cpu.system,
    }


def linux_thread_names(process: psutil.Process) -> dict[str, int]:
    names = Counter()
    tasks = Path(f"/proc/{process.pid}/task")
    for thread in process.threads():
        with suppress(OSError):
            names[(tasks / str(thread.id) / "comm").read_text().strip()] += 1
    return dict(names)


def broker_start(executable: str, config: Path, port: int, log, *, host: str = "127.0.0.1") -> subprocess.Popen:
    broker = subprocess.Popen([executable, "-c", str(config)], stdout=log, stderr=log)
    last_error = None
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if broker.poll() is not None:
            raise RuntimeError(f"Mosquitto exited with {broker.returncode}; see broker log")
        try:
            with socket.create_connection((host, port), timeout=0.1):
                return broker
        except OSError as error:
            last_error = error
            time.sleep(0.01)
    broker.kill()
    broker.wait()
    raise TimeoutError(f"Mosquitto startup timed out probing {host}:{port}: {last_error}") from last_error


def stop(process: subprocess.Popen) -> None:
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def distribution(values: list[int]) -> dict:
    if not values:
        return {}
    values = sorted(values)
    return {
        "samples": len(values),
        **{f"p{percentile}_ns": values[(len(values) - 1) * percentile // 100] for percentile in [50, 95, 99]},
        "max_ns": values[-1],
    }


def run_case(
    args,
    consumer: str,
    mode: str,
    count: int,
    protocol: int,
    qos: int,
    scenario: str,
    transport: str,
    repetition: int,
    stage: list[Path] | None,
) -> dict:
    label = f"{consumer}-{mode}-{count}-v{protocol}-q{qos}-{scenario}-{transport}-{repetition}"
    environment = os.environ.copy()
    environment["RUMQTTC_EXECUTION_ROUNDS"] = str(args.rounds)
    environment["RUMQTTC_EXECUTION_TRANSPORT"] = transport
    environment["RUMQTTC_EXECUTION_HOST"] = args.dial_host
    child = broker = peer_broker = None
    reader = None
    sampler = None
    stop_sampling = threading.Event()
    result: dict[str, Any] = {
        "case": label,
        "consumer": consumer,
        "mode": mode,
        "clients": count,
        "protocol": protocol,
        "qos": qos,
        "scenario": scenario,
        "transport": transport,
        "dial_host": args.dial_host,
        "listen_address": str(args.listen_address),
        "repetition": repetition,
        "status": "incomplete",
    }
    with tempfile.TemporaryDirectory(prefix="rumqtt-execution-") as directory:
        directory = Path(directory)
        listen_host = str(args.listen_address)
        family = socket.AF_INET if args.listen_address.version == 4 else socket.AF_INET6
        peer_port = None
        with socket.socket(family) as reservation:
            reservation.bind((listen_host, 0))
            port = reservation.getsockname()[1]
            if scenario == "reconnect-peer":
                with socket.socket(family) as peer_reservation:
                    peer_reservation.bind((listen_host, 0))
                    peer_port = peer_reservation.getsockname()[1]
        environment["RUMQTTC_TEST_PORT"] = str(port)
        config = directory / "mosquitto.conf"
        lines = [f"listener {port} {listen_host}", "allow_anonymous true", "persistence false"]
        if os.name != "nt":
            lines.append(f"user {getpass.getuser()}")
        if transport in ["ws", "wss"]:
            lines.append("protocol websockets")
        if transport in ["tls", "wss"]:
            fixture_path = WORKSPACE / "c/tests/native/broker_fixture.py"
            spec = importlib.util.spec_from_file_location("execution_tls_fixture", fixture_path)
            assert spec is not None and spec.loader is not None
            fixture = importlib.util.module_from_spec(spec)
            sys.modules[spec.name] = fixture
            sys.path.insert(0, str(fixture_path.parent))
            try:
                spec.loader.exec_module(fixture)
            finally:
                sys.path.pop(0)
            fixture.make_tls_fixture(str(directory), server_ip=listen_host)
            lines += [
                f"cafile {directory / 'ca.pem'}",
                f"certfile {directory / 'server.pem'}",
                f"keyfile {directory / 'server.key'}",
            ]
            environment["RUMQTTC_EXECUTION_CA"] = str(directory / "ca.pem")
        config.write_text("\n".join(lines) + "\n")
        with (
            (args.output / f"{label}.broker.log").open("w") as broker_log,
            (args.output / f"{label}.stderr.log").open("w") as child_log,
        ):
            try:
                broker = broker_start(args.mosquitto, config, port, broker_log, host=listen_host)
                if peer_port is not None:
                    peer_config = directory / "peer.conf"
                    peer_config.write_text("\n".join([f"listener {peer_port} {listen_host}", *lines[1:]]) + "\n")
                    with (args.output / f"{label}.peer-broker.log").open("w") as peer_log:
                        peer_broker = broker_start(args.mosquitto, peer_config, peer_port, peer_log, host=listen_host)
                    environment["RUMQTTC_EXECUTION_LISTEN_ADDRESS"] = listen_host
                    environment["RUMQTTC_EXECUTION_PEER_PORT"] = str(peer_port)
                binary = args.shards_binary if mode == "shards" else args.binary
                command = [str(binary.resolve()), mode, str(count), str(protocol), str(qos), scenario]
                if consumer == "python":
                    assert stage is not None
                    environment["PYTHONPATH"] = str(stage[mode == "shards"])
                    command = [
                        sys.executable,
                        "-u",
                        str(Path(__file__).with_name("execution_python.py")),
                        mode,
                        str(count),
                        str(protocol),
                        str(qos),
                        scenario,
                    ]
                child = subprocess.Popen(
                    command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=child_log, text=True, env=environment
                )
                assert child.stdout is not None and child.stdin is not None
                stdout = child.stdout
                output: queue.Queue[tuple[int, str] | None] = queue.Queue()

                def read_output():
                    for line in stdout:
                        output.put((benchmark_clock_ns(), line))
                    output.put(None)

                reader = threading.Thread(target=read_output)
                reader.start()

                def message(phase=None, *, timeout=120):
                    try:
                        received = output.get(timeout=timeout)
                    except queue.Empty as error:
                        raise TimeoutError(f"timed out waiting for consumer phase {phase or 'startup'}") from error
                    if received is None:
                        raise RuntimeError("consumer exited before its next barrier")
                    received_ns, line = received
                    record = json.loads(line)
                    if phase is not None and record.get("phase") != phase:
                        raise RuntimeError(f"expected consumer phase {phase}, got {record.get('phase')}")
                    return received_ns, record

                def resume():
                    child.stdin.write("\n")
                    child.stdin.flush()

                process = psutil.Process(child.pid)
                _, result["startup"] = message()
                if result["startup"]["phase"] == "failed_start":
                    # The consumer may finish its cleanup before we can sample it.
                    with suppress(psutil.NoSuchProcess, psutil.AccessDenied):
                        result["failed_start_resources"] = snapshot(process)
                    error = result["startup"].get("error", "").lower()
                    resource_error = any(
                        message in error
                        for message in [
                            "resource temporarily unavailable",
                            "cannot allocate memory",
                            "not enough memory",
                            "insufficient system resources",
                        ]
                    )
                    result["status"] = "resource_limit" if resource_error else "failed"
                    result["error"] = result["startup"].get("error", "unknown startup error")
                    child.wait(timeout=60)
                else:
                    result["connected"] = snapshot(process)
                    time.sleep(0.2)
                    result["idle"] = snapshot(process)
                    if sys.platform == "linux":
                        result["idle_thread_names"] = linux_thread_names(process)
                    if scenario == "reconnect-peer":
                        resume()
                        message("peer_active")
                        time.sleep(PEER_BASELINE_SECONDS)
                        resume()
                        message("burst_armed")
                        armed_threads = process.num_threads()
                        peak_threads = armed_threads

                        def sample_threads():
                            nonlocal peak_threads
                            while not stop_sampling.wait(THREAD_SAMPLE_SECONDS):
                                with suppress(psutil.NoSuchProcess):
                                    peak_threads = max(peak_threads, process.num_threads())

                        sampler = threading.Thread(target=sample_threads)
                        sampler.start()
                        stop(broker)
                        stopped_ns = benchmark_clock_ns()
                        resume()
                        progress_ns, _ = message("peer_progress", timeout=5)
                        remaining = RECONNECT_OUTAGE_SECONDS - (benchmark_clock_ns() - stopped_ns) / 1e9
                        time.sleep(max(0, remaining))
                        restart_ns = benchmark_clock_ns()
                        broker = broker_start(args.mosquitto, config, port, broker_log, host=listen_host)
                        connected_ns, _ = message("reconnected")
                        stop_sampling.set()
                        sampler.join()
                        sampler = None
                        result["after_reconnect"] = snapshot(process)
                        if sys.platform == "linux":
                            result["after_reconnect_thread_names"] = linux_thread_names(process)
                        result["reconnect_peer"] = {
                            "armed_threads": armed_threads,
                            "peak_threads": max(peak_threads, result["after_reconnect"]["threads"]),
                            "peer_progress_ns": progress_ns - stopped_ns,
                            "outage_started_ns": stopped_ns,
                            "outage_ns": restart_ns - stopped_ns,
                            "convergence_ns": connected_ns - restart_ns,
                        }
                    elif scenario == "reconnect":
                        stop(broker)
                        time.sleep(0.1)
                        broker = broker_start(args.mosquitto, config, port, broker_log, host=listen_host)
                    resume()
                    _, result["measurements"] = message("finished")
                    if scenario == "publish":
                        completed = len(result["measurements"]["completion_ns"])
                        expected = count * args.rounds
                        if completed != expected:
                            raise RuntimeError(f"expected {expected} publish completions, received {completed}")
                    reconnect = result.get("reconnect_peer")
                    if reconnect is not None:
                        measurements = result["measurements"]
                        starts = measurements["peer_burst_started_ns"]
                        first = bisect_left(starts, reconnect["outage_started_ns"])
                        if first == len(starts):
                            raise RuntimeError("no peer publishes started after broker exit")
                        measurements["peer_burst_started_ns"] = starts[first:]
                        measurements["peer_burst_ns"] = measurements["peer_burst_ns"][first:]
                        reconnect["pre_outage_samples"] = first
                    result["after_teardown"] = snapshot(process)
                    resume()
                    child.wait(timeout=60)
                    if child.returncode != 0:
                        raise RuntimeError(f"consumer exit status {child.returncode}")
                    result["status"] = "passed"
                    result["distributions"] = {
                        name: distribution(result["measurements"].get(name, []))
                        for name in [
                            "admission_ns",
                            "completion_ns",
                            "event_ns",
                            "loop_delay_ns",
                            "peer_baseline_ns",
                            "peer_burst_ns",
                        ]
                    }
            except Exception as error:
                result["status"] = "failed"
                result["error"] = str(error)
            finally:
                if sampler is not None:
                    stop_sampling.set()
                    sampler.join()
                if child is not None:
                    stop(child)
                    if reader is not None:
                        reader.join(timeout=10)
                if broker is not None:
                    stop(broker)
                if peer_broker is not None:
                    stop(peer_broker)
    (args.output / f"{label}.json").write_text(json.dumps(result, indent=2) + "\n")
    detail = f" ({result['error']})" if "error" in result else ""
    print(f"{label}: {result['status']}{detail}", flush=True)
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--consumers", nargs="+", choices=["c", "python"])
    parser.add_argument("--python-library", type=Path)
    parser.add_argument("--c-library", type=Path, help="Loaded shared C library, for artifact hashing")
    parser.add_argument("--shards-library", type=Path)
    parser.add_argument("--shards-binary", type=Path, help="Private two-current-thread-runtime prototype only")
    parser.add_argument("--shards-python-library", type=Path)
    parser.add_argument("--mosquitto", default=os.environ.get("MOSQUITTO_BIN", "mosquitto"))
    parser.add_argument("--listen-address", type=ipaddress.ip_address, default="127.0.0.1", help="broker loopback IP")
    parser.add_argument("--dial-host", help="client hostname or IP (defaults to the broker's listen address)")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--counts", type=int, nargs="+", default=[1, 10, 100, 1000])
    parser.add_argument("--protocols", type=int, nargs="+", choices=[1, 2], default=[1, 2])
    parser.add_argument("--qos", type=int, nargs="+", choices=[0, 1, 2], default=[0, 1, 2])
    parser.add_argument(
        "--scenarios",
        nargs="+",
        choices=["idle", "publish", "incoming", "periodic", "reconnect", "reconnect-peer", "hotspot"],
        default=["idle", "publish", "incoming", "periodic", "reconnect"],
    )
    parser.add_argument("--transports", nargs="+", choices=["tcp", "tls", "ws", "wss"], default=["tcp"])
    parser.add_argument("--repetitions", type=int, default=7)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument(
        "--require-all", action="store_true", help="Fail the matrix even for resource-limited startup cases"
    )
    args = parser.parse_args()
    consumers = args.consumers or (["c", "python"] if args.python_library else ["c"])
    if any(count < 1 or count > 1000 for count in args.counts) or not 1 <= args.rounds <= 1000 or args.repetitions < 1:
        parser.error("Counts and rounds must be 1..1000 and repetitions must be positive")
    if args.consumers and "python" in args.consumers and not args.python_library:
        parser.error("The Python consumer requires --python-library")
    if not args.listen_address.is_loopback:
        parser.error("--listen-address must be a loopback IP")
    if "reconnect-peer" in args.scenarios and (consumers != ["c"] or args.transports != ["tcp"] or args.qos != [1]):
        parser.error("reconnect-peer requires the C consumer, TCP, and QoS 1")
    args.dial_host = args.dial_host or str(args.listen_address)
    args.output.mkdir(parents=True, exist_ok=True)
    metadata = {
        "platform": platform.platform(),
        "python": sys.version,
        "cpus": os.cpu_count(),
        "cpu_affinity": psutil.Process().cpu_affinity() if hasattr(psutil.Process, "cpu_affinity") else None,
        "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=WORKSPACE, text=True).strip(),
        "broker": subprocess.run([args.mosquitto, "-h"], capture_output=True, text=True).stdout.splitlines()[:3],
        "rounds": args.rounds,
        "repetitions": args.repetitions,
        "dial_host": args.dial_host,
        "listen_address": str(args.listen_address),
        "resolved_addresses": list(
            dict.fromkeys(address[0] for *_, address in socket.getaddrinfo(args.dial_host, 0, type=socket.SOCK_STREAM))
        ),
        "binary": str(args.binary.resolve()),
        "binary_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
        "c_library_sha256": hashlib.sha256(args.c_library.read_bytes()).hexdigest() if args.c_library else None,
        "shards_library_sha256": hashlib.sha256(args.shards_library.read_bytes()).hexdigest()
        if args.shards_library
        else None,
        "source_sha256": {
            str(path.relative_to(WORKSPACE)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in [
                WORKSPACE / "Cargo.lock",
                Path(__file__).resolve(),
                Path(__file__).with_name("execution.c").resolve(),
                Path(__file__).with_name("execution_python.py").resolve(),
                WORKSPACE / "c/tests/native/broker_fixture.py",
                *sorted((WORKSPACE / "wrapper-core/src").rglob("*.rs")),
                *sorted((WORKSPACE / "c/src").rglob("*.rs")),
                *sorted((WORKSPACE / "python/src").rglob("*.rs")),
            ]
        },
        "resource_environment": {key: os.environ.get(key) for key in ["RUST_MIN_STACK", "MALLOC_ARENA_MAX"]},
        "python_library_sha256": hashlib.sha256(args.python_library.read_bytes()).hexdigest()
        if args.python_library
        else None,
        "shards_binary_sha256": hashlib.sha256(args.shards_binary.read_bytes()).hexdigest()
        if args.shards_binary
        else None,
        "shards_python_library_sha256": hashlib.sha256(args.shards_python_library.read_bytes()).hexdigest()
        if args.shards_python_library
        else None,
    }
    if "reconnect-peer" in args.scenarios:
        metadata["reconnect_peer"] = {
            "baseline_seconds": PEER_BASELINE_SECONDS,
            "minimum_outage_seconds": RECONNECT_OUTAGE_SECONDS,
            "thread_sample_seconds": THREAD_SAMPLE_SECONDS,
        }
    (args.output / "environment.json").write_text(json.dumps(metadata, indent=2) + "\n")
    stage = None
    if args.shards_binary and args.python_library and not args.shards_python_library:
        parser.error("Python shard comparisons require --shards-python-library")
    if args.python_library:
        stage = []
        for name, library in [("shared", args.python_library), ("shards", args.shards_python_library)]:
            destination = WORKSPACE / f"target/execution-python-{name}"
            if library:
                shutil.copytree(WORKSPACE / "python/python/rumqttc", destination / "rumqttc", dirs_exist_ok=True)
                shutil.copy2(library, destination / "rumqttc" / ("_native" + sysconfig.get_config_var("EXT_SUFFIX")))
            stage.append(destination)
    failures = []
    for repetition in range(args.repetitions):
        for consumer, count, protocol, qos, scenario, transport in itertools.product(
            consumers, args.counts, args.protocols, args.qos, args.scenarios, args.transports
        ):
            if scenario in ["idle", "reconnect"] and qos != args.qos[0]:
                continue
            modes = ["dedicated", "shared"] + (["shards"] if args.shards_binary else [])
            offset = repetition % len(modes)
            modes = modes[offset:] + modes[:offset]
            for mode in modes:
                result = run_case(args, consumer, mode, count, protocol, qos, scenario, transport, repetition, stage)
                if result["status"] == "failed" or (args.require_all and result["status"] != "passed"):
                    failures.append(result["case"])
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
