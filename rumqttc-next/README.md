# rumqttc-next

[![crates.io page](https://img.shields.io/crates/v/rumqttc-next.svg)](https://crates.io/crates/rumqttc-next)
[![docs.rs page](https://docs.rs/rumqttc-next/badge.svg)](https://docs.rs/rumqttc-next)

`rumqttc-next` is the default MQTT 5 client crate in the rumqtt family.
It is a facade over `rumqttc-v5-next` and re-exports that crate's public API unchanged.

Existing upstream `rumqttc` users should see the workspace [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/main/MIGRATION.md) for package names,
API changes, and porting recipes.

## Scope

- Use `rumqttc-next` when you want the current MQTT 5 client under the traditional `rumqttc` API surface.
- Use `rumqttc-v5-next` when you want the explicit protocol-scoped package name.
- Use `rumqttc-v4-next` when you need MQTT 3.1.1 instead of MQTT 5.

## Installation

```bash
cargo add rumqttc-next@0.35.0
```

## Features

This crate forwards the MQTT 5 client features from `rumqttc-v5-next`, including:

- `use-rustls` / `use-rustls-no-provider` / `use-rustls-aws-lc` / `use-rustls-ring`
- `use-rustls-graviola` (requires a supported `x86_64` or `aarch64` CPU)
- `rustls-platform-verifier`
- `custom-tls`
- `websocket`
- `proxy`
- `auth-scram` (enables the SCRAM examples in `rumqttc-v5-next`)
- `url`
- `stream`
- `session-recovery` (opt-in managed-owner recovery coordination)
- `tracing`
- `tracing-log-compat`

`session-recovery` is disabled by default. Without it, the recovery gate and its
allocations, identity copies, and poll-time checks and locking are compiled out.
Native wrappers enable it automatically.

See the `rumqttc-v5-next` documentation for the full API and examples.

The optional `async-redirect` feature enables `RedirectPolicy::new_async` for
deferred redirect approval. Synchronous policies remain available by default.

The optional `bounded-publish` feature forwards to `rumqttc-v5-next` and enables
retained publish budgets and detailed terminal transmission outcomes. It is disabled
by default; ordinary publish notices and strict capability admission remain available
without it. See the [MQTT 5 client documentation](../rumqttc-v5/README.md) for usage.
