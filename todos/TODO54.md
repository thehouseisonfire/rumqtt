# C Wrapper Asynchronous Retry Decisions

Status: deferred pending a concrete use case beyond [TODO34.md](TODO34.md).

## Goal

Allow an application to decide whether and when to retry an eligible failure
in MQTT v4 or v5. Keep the callback independent of the
[scheduling commands](TODO53.md) and preserve native ownership of MQTT recovery.

## Implementation

- [ ] Before adding a public callback, document a use case that the classified
  policy and scheduling commands cannot reasonably address.
- [ ] Add opt-in, owned asynchronous decision registration in wrapper-core
  and C. Provide typed, sanitized failure context and attempt information.
  Document reentrancy and require prompt callback return so shared runtime
  workers remain available.
- [ ] Allow stop, delay, or retry only for eligible failures. Preserve mandatory
  terminal errors, retry budgets, absolute deadlines, shutdown, and native
  session and redirect reconciliation. Recheck eligibility before starting a
  cycle. If TODO53 is present, define how a decision interacts with a pause,
  a requested attempt, and the existing backoff deadline.
- [ ] Bound decision time and define timeout, abandonment, and cancellation
  outcomes explicitly. Never fall back to implicit unlimited retries. Reject
  stale or duplicate responses and release the callback owner exactly once.
- [ ] Keep direct Rust polling unchanged. Confine decision processing to
  eligible failures and avoid per-packet work or callback allocations for
  clients without a registration.

## Verification and completion

- [ ] Exercise stop, delay, and retry through wrapper-core and native C callers
  for both protocols. Verify sanitized context, attempt counts, and enforcement
  of terminal limits even when a response races shutdown or deadline expiry.
- [ ] Test timeout, abandonment, cancellation, stale, duplicate, and reentrant
  responses, including responses after client destruction. Verify exactly-once
  owner release on every exit path.
- [ ] Verify other clients on a shared worker keep progressing while decisions
  are pending. Measure concurrent reconnects and compare connected throughput,
  latency, idle CPU, and per-client memory with and without registration.
- [ ] Update the additive C header and exports, callback ownership documentation,
  parity records, and root changelog. Run the C ABI and parity checks.
