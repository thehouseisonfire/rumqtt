# rumqttc-next 0.35.0

This stable release includes the client changes from
[0.35.0-alpha-1](https://github.com/thehouseisonfire/rumqtt/releases/tag/rumqttc-next-0.35.0-alpha-1).

- Keep-alive probes continue during publish and subscription traffic. [#14](https://github.com/thehouseisonfire/rumqtt/issues/14)
- `Connection::try_recv()` drives the event loop and resumes pending work across receive calls. [#15](https://github.com/thehouseisonfire/rumqtt/issues/15)
- Both synchronous clients support tracked publishes. [#16](https://github.com/thehouseisonfire/rumqtt/issues/16)

Synchronous clients that access the event loop directly should follow the
[migration guide](https://github.com/thehouseisonfire/rumqtt/blob/rumqttc-next-0.35.0/MIGRATION.md#synchronous-receive), which now includes a
`recv_timeout()` example.
