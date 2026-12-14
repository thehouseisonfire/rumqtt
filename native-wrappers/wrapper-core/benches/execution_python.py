"""Fresh-process asyncio wrapper consumer; requires a benchmark-testing extension."""

import asyncio
import gc
import json
import os
import sys
import time
from pathlib import Path

from rumqttc import (
    MqttClient,
    MqttClientOptions,
    MqttError,
    ProtocolVersion,
    PublishOptions,
    QoS,
    Subscription,
    TcpTransport,
    TlsOptions,
    TlsTransport,
    WebSocketTransport,
    WssTransport,
    _native,
)

CLIENT_STARTUP_TIMEOUT = 15


async def until_event(client, wanted, *, startup_attempts=None):
    while True:
        response = json.loads(await client._native.next_event())
        event = response.get("event", {})
        if not response.get("ok") or response.get("done") or event.get("type") in ["driverError", "closed"]:
            raise RuntimeError(f"Event stream ended before {wanted}: {response}")
        if event.get("type") == wanted:
            return
        if startup_attempts is not None and event.get("type") == "disconnected" and event.get("phase") == "attempt":
            startup_attempts["failed_attempts"] += 1
            startup_attempts.setdefault("first_attempt_error", event["error"])
            startup_attempts["last_attempt_error"] = event["error"]


async def connect_and_observe(client, startup_attempts):
    # The connection observer and the bounded event queue are independent. Keep
    # draining failed attempts while connect() waits for the first success.
    connected = asyncio.create_task(until_event(client, "connected", startup_attempts=startup_attempts))
    try:
        await client.connect()
        await connected
    finally:
        connected.cancel()
        await asyncio.gather(connected, return_exceptions=True)


async def main():
    mode, count, protocol, qos, scenario = sys.argv[1:]
    count, protocol, qos = int(count), int(protocol), int(qos)
    if count <= 0:
        raise ValueError("client count must be positive")
    client = None
    rounds = int(os.environ.get("RUMQTTC_EXECUTION_ROUNDS", "10"))
    contexts = [
        _native._BenchmarkExecutionContext(count)
        for _ in range(0 if mode == "dedicated" else 2 if mode == "shards" else 1)
    ]
    transport_name = os.environ.get("RUMQTTC_EXECUTION_TRANSPORT", "tcp")
    host = os.environ.get("RUMQTTC_EXECUTION_HOST", "127.0.0.1")
    url_host = f"[{host}]" if ":" in host else host
    port = int(os.environ["RUMQTTC_TEST_PORT"])
    tls = (
        TlsOptions(ca=Path(os.environ["RUMQTTC_EXECUTION_CA"]).read_bytes())
        if transport_name in ["tls", "wss"]
        else TlsOptions()
    )
    transport = {
        "tcp": lambda: TcpTransport(),
        "tls": lambda: TlsTransport(tls),
        "ws": lambda: WebSocketTransport(f"ws://{url_host}:{port}/mqtt"),
        "wss": lambda: WssTransport(f"wss://{url_host}:{port}/mqtt", tls),
    }[transport_name]()
    clients = []
    started = time.perf_counter_ns()
    for index in range(count):
        client_id = f"execution-python-{index}"
        client = MqttClient(
            MqttClientOptions(
                protocol=ProtocolVersion.MQTT_3_1_1 if protocol == 1 else ProtocolVersion.MQTT_5_0,
                broker_host=host,
                broker_port=port,
                transport=transport,
                client_id=client_id,
                event_capacity=1024,
            )
        )
        if contexts:
            client._native._benchmark_set_execution(contexts[index % len(contexts)])
        startup_attempts = {"failed_attempts": 0}
        try:
            await asyncio.wait_for(connect_and_observe(client, startup_attempts), CLIENT_STARTUP_TIMEOUT)
        except Exception as error:
            failure = {
                "phase": "failed_start",
                "started_clients": len(clients),
                "client_id": client_id,
                "error": str(error),
                **startup_attempts,
            }
            if isinstance(error, asyncio.TimeoutError):
                failure["error"] = f"client startup timed out after {CLIENT_STARTUP_TIMEOUT} seconds"
                failure["error_code"] = "STARTUP_TIMEOUT"
            elif isinstance(error, MqttError):
                failure["error_code"] = error.code
            print(json.dumps(failure), flush=True)
            await asyncio.gather(*(owner.close_now() for owner in [*clients, client]), return_exceptions=True)
            for context in contexts:
                context.shutdown()
                await asyncio.to_thread(context.join, 30000)
            return
        clients.append(client)
        if scenario == "incoming":
            await client.subscribe([Subscription("execution/traffic", QoS.AT_MOST_ONCE)])
    print(json.dumps({"phase": "ready", "startup_ns": time.perf_counter_ns() - started}), flush=True)
    await asyncio.to_thread(sys.stdin.readline)
    admission, completion, events, loop_delay = [], [], [], []

    async def loop_probe():
        while True:
            before = time.perf_counter_ns()
            await asyncio.sleep(0.005)
            loop_delay.append(max(0, time.perf_counter_ns() - before - 5_000_000))

    probe = asyncio.create_task(loop_probe())
    busy_admitted = 0
    stop_busy = False

    async def busy_publish():
        nonlocal busy_admitted
        while not stop_busy:
            await clients[0].publish("execution/busy", b"x" * 64, PublishOptions(qos=QoS.AT_MOST_ONCE))
            busy_admitted += 1

    producers = [asyncio.create_task(busy_publish()) for _ in range(8)] if scenario == "hotspot" else []
    started = time.perf_counter_ns()
    if scenario == "reconnect":
        # Drain each bounded queue while other clients are still reconnecting.
        await asyncio.gather(*(until_event(client, "connected") for client in clients))
    elif scenario == "idle":
        await asyncio.sleep(0.2)
    else:

        async def publish(client):
            begin = time.perf_counter_ns()
            await client.publish("execution/traffic", b"x" * 64, PublishOptions(qos=QoS(qos)))
            completion.append(time.perf_counter_ns() - begin)

        for _ in range(rounds):
            if scenario == "periodic":
                await asyncio.sleep(0.1)
            begin = time.perf_counter_ns()
            await asyncio.gather(*(publish(client) for client in (clients[:1] if scenario == "incoming" else clients)))
            if scenario == "incoming":
                for client in clients:
                    await until_event(client, "publish")
                    events.append(time.perf_counter_ns() - begin)
    elapsed = time.perf_counter_ns() - started
    stop_busy = True
    await asyncio.gather(*producers)
    probe.cancel()
    await asyncio.gather(probe, return_exceptions=True)
    teardown = time.perf_counter_ns()
    for context in contexts:
        context.shutdown()
    await asyncio.gather(*(client.close_now() for client in clients))
    clients.clear()
    del client
    gc.collect()
    for context in contexts:
        await asyncio.to_thread(context.join, 30000)
    print(
        json.dumps(
            {
                "phase": "finished",
                "elapsed_ns": elapsed,
                "busy_admitted": busy_admitted,
                "teardown_ns": time.perf_counter_ns() - teardown,
                "admission_ns": admission,
                "completion_ns": completion,
                "event_ns": events,
                "loop_delay_ns": loop_delay,
            }
        ),
        flush=True,
    )
    await asyncio.to_thread(sys.stdin.readline)


if __name__ == "__main__":
    asyncio.run(main())
