# rumqttc-next 0.35.0-alpha

This prerelease is based on 0.34.0 and contains three targeted client changes for
MQTT 3.1.1 and MQTT 5. The wider development work on `main` is reserved for 0.36.0.

- [#14](https://github.com/thehouseisonfire/rumqtt/issues/14) restores periodic
  keep-alive probes during publish and subscription traffic, so successful local
  writes no longer hide a missing PINGRESP.
- [#15](https://github.com/thehouseisonfire/rumqtt/issues/15) fixes synchronous
  polling. Repeated `Connection::try_recv()` calls advance the handshake and
  service timers while preserving unfinished work between calls.
- [#16](https://github.com/thehouseisonfire/rumqtt/issues/16) adds synchronous
  tracked publishing with blocking and immediate admission options.

Code that accessed the public `Connection::eventloop` field needs to migrate to
the accessors or `try_into_parts()`. The
[synchronous receive migration guide](MIGRATION.md#synchronous-receive)
describes when the event loop is available and how to keep using its runtime.
