# mqttbytes-core-next

[![crates.io page](https://img.shields.io/crates/v/mqttbytes-core-next.svg)](https://crates.io/crates/mqttbytes-core-next)
[![docs.rs page](https://docs.rs/mqttbytes-core-next/badge.svg)](https://docs.rs/mqttbytes-core-next)

`mqttbytes-core-next` contains shared MQTT packet primitives used by the
`mqttbytes-v4-next` and `mqttbytes-v5-next` protocol crates. It supports
allocator-free `no_std` environments as well as hosted clients.

## Features

- No features: checked MQTT framing, cursors, validation, and slice writing using `core` only.
- `alloc`: allocation-backed compatibility helpers and `bytes` integration.
- `std` (default): the `alloc` API plus standard-library integration.

`std` implies `alloc`. The empty-feature dependency graph does not contain
`bytes` or another runtime dependency.

## Scope

- Shared `QoS`, topic, ping, checked cursor, framing, and primitive byte helpers.
- Reused by both version-specific packet codec crates.
- Intended mainly for the rumqtt client family and advanced integrations that need low-level MQTT building blocks.

This crate is not a full MQTT client and does not provide networking, event loops, or broker session management.
