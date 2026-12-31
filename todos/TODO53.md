# C Wrapper Reconnect Scheduling Commands

Status: open (optional follow-up to [TODO34.md](TODO34.md)).

## Goal

Let a host pause reconnects during an outage, resume the existing schedule,
or request one attempt when connectivity returns. Implement the three commands
together in wrapper-core and C for MQTT v4 and v5. This work can ship
independently of [custom retry decisions](TODO54.md).

## Implementation

- [ ] Serialize pause-next-attempt, resume, and request-attempt with the start
  of each connection cycle. Define how callers observe acceptance or rejection,
  including concurrent commands and commands received after terminal shutdown.
- [ ] Pause gates future cycles. Preserve an attempt already underway and keep
  keepalive, ACK, and AUTH processing active on healthy connections. Any future
  active-attempt cancellation needs a separate transition with native cleanup.
- [ ] Resume honors the existing backoff deadline. Request-attempt advances
  one eligible cycle. Specify when it may bypass pause or backoff, whether
  pause persists afterward, and how repeated requests are handled.
- [ ] Preserve retry accounting and native session and redirect handling.
  Commands cannot reset or bypass budgets, mandatory terminal decisions,
  shutdown, or absolute deadlines. Keep admission bounded and diagnostics,
  completion observation, and shutdown responsive while paused.
- [ ] Use the existing [reconnect wait](../native-wrappers/wrapper-core/src/runtime.rs)
  to gate new cycles. Keep direct Rust polling unchanged and avoid extra
  per-packet work or polling for commands while connected.

## Verification and completion

- [ ] Exercise both protocols through wrapper-core and native C callers. Race
  commands against each other, a ready retry timer, and the start of a cycle.
  Verify one requested cycle consumes at most one retry and never grants a
  free retry. Check active attempts and healthy connections remain undisturbed.
- [ ] Test bounded admission, immediate and graceful shutdown, and ordered
  deadline cleanup while paused. Verify exhaustion and terminal errors prevent
  further attempts. If TODO54 is present, a request cannot bypass a pending
  decision or reverse a stop.
- [ ] Verify a paused client allows peers on a shared worker to progress.
  Compare connected throughput, latency, idle CPU, and per-client memory
  against the existing policy with controls unused and enabled.
- [ ] Update the additive C header and exports, usage documentation, parity
  records, and root changelog. Run the C ABI and parity checks.
