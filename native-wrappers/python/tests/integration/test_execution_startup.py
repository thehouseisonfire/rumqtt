import asyncio
import runpy
from pathlib import Path

from rumqttc import MqttClient, MqttClientOptions, ProtocolVersion


def test_benchmark_drains_failed_attempts_before_connect_completes():
    benchmark = Path(__file__).resolve().parents[3] / "wrapper-core/benches/execution_python.py"
    connect_and_observe = runpy.run_path(str(benchmark))["connect_and_observe"]

    async def exercise():
        attempts = 0
        broker_closed = asyncio.Event()

        async def handle_connection(reader, writer):
            nonlocal attempts
            accepted = False
            try:
                # The fixture's short CONNECT fits in one remaining-length byte.
                header = await reader.readexactly(2)
                assert header[0] == 0x10 and header[1] < 128
                await reader.readexactly(header[1])
                attempts += 1
                accepted = attempts == 4
                if accepted:
                    writer.write(b"\x20\x03\x00\x00\x00")
                    await writer.drain()
                    await reader.read()
            finally:
                writer.close()
                await writer.wait_closed()
                if accepted:
                    broker_closed.set()

        server = await asyncio.start_server(handle_connection, "127.0.0.1", 0)
        async with server:
            client = MqttClient(
                MqttClientOptions(
                    protocol=ProtocolVersion.MQTT_5_0,
                    broker_host="127.0.0.1",
                    broker_port=server.sockets[0].getsockname()[1],
                    client_id="retry-startup",
                    event_capacity=1,
                    event_delivery_timeout=1,
                )
            )
            observed: dict[str, object] = {"failed_attempts": 0}
            try:
                await asyncio.wait_for(connect_and_observe(client, observed), 10)
                assert attempts == 4
                assert observed["failed_attempts"] == 3
                for key in ("first_attempt_error", "last_attempt_error"):
                    error = observed[key]
                    assert isinstance(error, dict)
                    assert error["code"]
                assert (await client.diagnostics()).connected
            finally:
                await client.close_now()
                if attempts == 4:
                    await asyncio.wait_for(broker_closed.wait(), 5)

    asyncio.run(exercise())
