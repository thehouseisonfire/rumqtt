## [Unreleased]

### Changed

- MQTT 3.1.1 and MQTT 5 reduce the CPU cost of publishing through managed
  request channels. Polling skips locks on idle buffered lanes, and a
  blocked producer wakes through its own async or blocking wait mechanism.

- **Breaking change for Rust packet literals.** MQTT 3.1.1 and MQTT 5
  `Publish` gain a local `delivery_id`. Add `delivery_id: None` to struct
  literals or use `Publish::new`. The field adds eight bytes to each
  `Publish` on x86-64, including queued outgoing requests. Packet equality,
  MQTT encoding and persisted session formats are unchanged.

- Require Rust 1.89 or later for the client, codec, and native wrapper crates.

- **Breaking change for Rust TLS clients.** Rustls is the only built-in TLS
  engine in v4, v5, and the MQTT 5 facade. The `use-native-tls` feature,
  native configuration variants, and `tokio_native_tls` re-export are removed.
  Enable `custom-tls` to use a `TlsHandshakeConnector` without Rustls. The
  `rustls-platform-verifier` feature adds opt-in OS certificate verification
  through `TlsConfiguration::try_rustls_with_platform_verifier`. The native
  wrappers provide their native backend through an internal connector.
  See the [TLS migration guide](MIGRATION.md#migrating-from-use-native-tls).

- Rust v4/v5 clients and native wrappers: Replace `async-http-proxy` with a
  shared HTTP CONNECT handshake. Accept all successful 2xx responses and preserve
  tunnel bytes received alongside the response headers. CONNECT accepts URI
  registered names and tolerates leading empty lines in proxy responses.
  Proxies that support scoped IPv6 destinations receive the configured zone
  identifier, including raw names such as `%eth+0`. CONNECT forwards Unicode
  broker names as UTF-8 for proxies that accept them. Use the ASCII (IDNA) form
  for broader interoperability. `ProxyError::Http` now carries
  `rumqttc_core::HttpProxyError`.

- Rust v4/v5 TLS examples: Use Rustls's explicit crypto provider builder.
- Native wrappers: Update the Windows bindings dependency to `windows-sys` 0.101.
- C TLS profiles: Clarify how mixed TLS 1.2 and 1.3 cipher lists interact with
  version restrictions. Give the combined-trust test distinct CA names and
  report unexpected connection outcomes on the first attempt.
- C packaging: Install `rumqttc.dll` with Cargo's Windows import library so
  shared consumers can load it. Release archives keep the versioned DLL and its
  matching import library.

- Native wrappers and Rust v5: Update SCRAM, Python bindings, and parity-audit
  dependencies.
- Rust v4/v5 clients and native wrappers: Restore periodic keep-alive PINGREQs
  regardless of application traffic. QoS 0 publishes and automatic responses no
  longer suppress liveness probes or postpone detection of a missing PINGRESP.
  Preserve buffered-response handling, disabled keep-alive, and MQTT 5 Server
  Keep Alive overrides. Busy connections now send periodic pings as well.
  Bound SUBSCRIBE/UNSUBSCRIBE control bursts together with normal requests so
  sustained control traffic cannot starve broker packets, keep-alive probes, or
  missing-PINGRESP detection. Immediate disconnect retains priority. When both
  publish and control traffic are saturated, this arbitration can increase
  publish throughput while reducing control throughput and increasing control
  latency.
- Wrapper-core: Reclaim string panic payloads caught at custom transport boundaries
  while keeping opaque host payload destructors outside driver teardown.
- Python: Stop native asyncio completion delivery before interpreter teardown
  to prevent a crash when connection or event observations are still pending.
- Wrapper validation: Load the Windows certificate provider explicitly in each
  platform trust fixture command, including preflight checks and cleanup. Gate
  the native integration overflow burst on observed subscription completion and
  wait for transport closure before draining events.
- Wrapper-core: Deliver queued events before terminal driver status even when a
  blocking receiver selects the terminal channel concurrently with event delivery.
- Wrapper validation: Handle expected TLS handshake cancellation, portable socket
  option values and platform trust paths in native fixtures. Remove scheduler and
  process initialization assumptions from admission and execution checks, and keep
  TLS ownership tests independent of platform roots under Miri.
- Native wrappers: Enable C11 atomics in the shared MSVC test configuration and
  raise wrapper-core's compile-time recursion limit for the async driver.

- Rust v4/v5: Fairly arbitrate normal requests, incoming packets and keepalive so
  sustained publish traffic cannot starve broker acknowledgements. Bound request
  bursts to amortize idle socket probes, and keep ordinary outbound I/O separate
  from response deadlines to avoid per-publish timeout wrappers. Admit buffered
  requests without constructing receive futures and create response timers only
  when writes block. Preserve
  immediate disconnect and control request priority. Check ready incoming packets
  before declaring a missing PINGRESP after a scheduling stall, including with
  ordered shutdown enabled. Deliver events from that scan before surfacing a
  connection failure so acknowledged incoming publishes survive timeout cleanup.
  Select on initial frame reads and finish protocol batches after arbitration so
  write backpressure cannot cause normal requests or keepalive timers to cancel
  acknowledgements. Bound response feeding and flushing with one
  `NetworkOptions::connection_timeout` budget in both clients. Expiry closes the
  transport and reports an I/O `TimedOut` error after delivering committed events
  and completing collected notices. Restore the previous response deadline when
  polling is cancelled so an expired budget cannot affect later requests. Probe
  ready keepalive responses independently of Tokio's cooperative budget so a
  scheduling yield cannot be mistaken for a missing PINGRESP.
  Resume keepalive scans across polls when their packet budget is exhausted,
  delivering committed events between batches. Share one absolute
  `connection_timeout` budget across those scans so continuous unrelated traffic
  cannot indefinitely mask a missing response.
  On ordered deadline cancellation, close the transport and resolve the shutdown
  notice immediately while delivering committed incoming events before the final
  polling error. Preserve event delivery when cancellation interrupts a keepalive
  scan or an ordinary read batch after an acknowledgement was flushed.
  Enforce expired ordered deadlines before delivering events deferred by an
  earlier read failure, closing the transport and resolving the shutdown notice
  on that poll while retaining the queued notifications and acknowledgements.
- Wrapper-core: Cancel synchronous TLS callback relay waits during deferred
  handshake teardown, including callbacks queued as cancellation begins, so
  driver joins cannot deadlock. Fix native C fixtures and the redirect example
  to compile with strict Darwin and MSVC warnings.

- Wrapper validation: Keep atomic updates compatible with the MSRV while passing
  Rust 1.99 deprecation checks, and mark terminal result observations as must-use.
  Cache and checksum the Windows Mosquitto installer and retry transient download
  failures before running broker-dependent suites.

- Wrapper validation: Check production protocol dependencies using Rust syntax,
  allowing test-only code and the maintained storage bridges. Keep acknowledgement
  packet conversion and topic-filter validation inside the backend. Add native
  C/Rust checkpoint cross-open tests for both MQTT versions, including Rust-written
  payloads verified on the wire after C recovery.

- Wrapper-core/C: Account for all peak administration key buffers in optional file
  stores. Rust operation results now return `FileStoreValue<T>`, retaining byte
  reservations until the final shared result owner releases them. The C ABI is unchanged.

- C: Add retained immutable application publish buffers with exactly-once release
  callbacks and immediate, tracked and deferred publish APIs. Owned payloads avoid
  the obligatory FFI copy while preserving validation, admission and completion
  behavior. Existing view APIs still copy. Document callback threading, logical
  accounting, pool pressure and final release/unload boundaries; include a bounded
  ownership example and reproducible copy/allocation measurements.

- Wrapper development: Park TODO49's external-TLS C API and further bridge
  redesign after corrected performance measurements and targeted profiling.
  Retain the private experiment and reproducible evidence; reopening requires a
  confirmed application need and renewed acceptance evidence.

- Wrapper-core/C: Apply one persistence deadline to file-store loading and queued
  checkpoint decoding. Timed-out decoding retains key exclusion until its work
  settles. Enable C11 atomics for the maintained restart fixture on MSVC.

- C file stores expose the native binary key and hashed filename through
  `rumqttc_file_store_operation_key`. Inspection now also supports
  `rumqttc_file_store_operation_path_copy` for present and absent checkpoints.
  Wrapper-core exposes these details through `FileStore::inspect_with_key`.

- Wrapper-core/C: Add optional `file-session-store` with owned execution contexts,
  retained file stores, durable v4/v5 attachment, metadata inspection, quarantine,
  operator clear, and bounded staging cleanup. Independent duplicate opens fail;
  client and administration leases survive timed-out filesystem work. Explicit
  context shutdown/join covers initialization, engine close and worker teardown.
  Defaults and application callback stores are preserved. See
  [the ownership contract](native-wrappers/file-session-stores.md).
  Wrapper-core Rust `StoreFailure` adds classifications; exhaustive matches must
  handle the new variants.

- Rust v4/v5: Add default-forwarding owned-save and bounded-load store hooks,
  bounded checkpoint encoding and allocation-budgeted decoding. The optional
  `owned-session-store` feature lets managed wrappers transfer snapshots to
  worker execution; ordinary event-loop save dispatch remains unchanged.

- Wrapper-core/C: Size optional readiness subscriber storage to observed fan-out.
  Preserve registration, revision/rearm, close, and cancellation behavior without
  adding APIs or notification machinery. The C host-loop example bounds event
  dispatch and drains available hints before rearming. Readiness remains disabled
  by default; its original performance and native-platform acceptance gates remain
  open. See [measurements](native-wrappers/wrapper-core/benches/readiness.md).
- Wrapper development: Add a private C/OpenSSL TLS-layer composition prototype,
  cancellation/resource-limit tests and reproducible native-versus-external TLS
  measurements for TODO49. Public connector ABI delivery remains gated on the
  [prototype's acceptance criteria](native-wrappers/wrapper-core/benches/tls-connector.md).

- C: Add `rumqttc_client_v5_publish_budget_snapshot_v2` to inspect the MQTT 5
  checkpoint-recovery admission gate alongside coherent publish usage and limits
  without polling the driver or consuming events. The size-versioned output
  preserves the existing scalar API. The flag can remain set after failed or
  cancelled restoration and does not indicate connection state or publish readiness.

- Wrapper-core/C: Preserve bounded structured native connection-failure evidence,
  including portable I/O kinds, target-specific OS codes, protocol packet context,
  size/count measurements and typed TLS/proxy/WebSocket causes. Add a size-versioned
  C error accessor and retain safe details through terminal operations and sanitized
  reconnect/exhaustion observations without retaining source owners. Freeze original
  connection provenance and preserve retry, delivery and broker-result behavior.
  See [native failure mappings](native-wrappers/native-failures.md).

- Wrapper-core/C: Add default-disabled native protocol observations for incoming
  control packets, exact outgoing packet kinds, and separately selected raw AUTH.
  Retain decoded reasons/properties in event-owned immutable storage, preserve
  existing AUTH lifecycle details and terminal ACK results, and keep ready
  completions observable during blocked diagnostic delivery. Selected events use
  the existing bounded queue and overflow contract; outgoing observations do not
  imply socket flush or peer receipt. C APIs are additive. Wrapper-core Rust
  `CommonConfig`/`OutgoingEvent` literals and exhaustive `WrapperEvent` matches
  must include the new selection/detail fields and observation variant. Python
  and JavaScript public event formats remain unchanged.

- **Breaking — wrapper-core Rust observations:** `IncomingPublish` adds
  `packet_id: Option<u16>` and `connection_generation: Option<u64>`; exhaustive
  struct literals must supply these fields. Native mappings retain the broker's
  QoS 1/2 identifier and snapshot the accepted connection generation. QoS 0 has
  no identifier. Python and JavaScript public event formats remain unchanged.

- **Breaking — MQTT v4/v5 disconnect configuration:** Add `DisconnectOptions`
  and `disconnect_with`/`try_disconnect_with` for configured graceful, timed graceful,
  and immediate disconnects. With `ordered-shutdown`, use `OrderedDisconnectOptions`
  and `disconnect_after_queued_with`/`try_disconnect_after_queued_with` for a separately
  awaited `DisconnectNotice`. MQTT v5 options accept independent reason and properties
  setters. Remove all v5 properties-specific disconnect methods; migrate, for example,
  `disconnect_with_properties(reason, properties)` to
  `disconnect_with(DisconnectOptions::graceful().reason(reason).properties(properties))`.
  Timed graceful calls use `graceful_with_timeout(timeout)`; immediate calls use
  `immediate()`; ordered calls use `OrderedDisconnectOptions::new().timeout(timeout)`.
  Existing non-properties shortcuts, admission semantics, timeout boundaries, wire behavior,
  and native-wrapper public APIs are preserved. See [disconnect migration](MIGRATION.md#disconnect-configuration).

- MQTT v4/v5: Retain publish-topic correctness checks and the prevalidated-topic
  fast path without adding a dependency. MQTT 5 avoids redundant Response Topic
  wildcard checks and allocates QoS 2 recovery tracking only for replayed PUBREL flows.
  Recovery tracking is released after active PUBREL flows drain or connection cleanup. Strict-admission clients
  no longer retain the legacy external Topic Alias repair snapshot; unmanaged
  and budget-only clients release it after repair, when reconnect starts, or on terminal shutdown.
  Protocol validation and recovery behavior remain enabled without new feature flags.

- MQTT 5: Allocate retained connection-failure packets and deferred connection
  errors on the failure path, reducing idle client and polling-task storage.
  Reuse the packet observation slot after taking its value and release it when
  the next MQTT handshake begins. Preserve the const observation API, full packet
  properties, and terminal event ordering. Construct authentication-failure
  callback errors only while an exchange is active.
- MQTT 5: Make publish payload-content validation opt-in with
  `PublishOptions::validate_payload(true)`. Callers declaring UTF-8 payloads must
  supply valid UTF-8; checked publishes reject invalid bytes before admission and
  skip redundant scans of `String`/`&str` inputs. Existing `IntoPublishPayload`
  implementations remain supported, with an optional `is_utf8_validated` guarantee.
  Keep Topic Name and MQTT property validation enabled independently of payload
  checks. Remove unnecessary packet clones from ordinary and tracked publish
  preparation. Native wrappers retain their existing pre-admission content checks
  under both capability admission policies without a second native-client scan.
- MQTT 5: Dispatch ordinary and replayed requests directly through the synchronous
  state machine, and install poll cancellation guards only for asynchronous AUTH
  transitions. Keep asynchronous enhanced authentication available to Rust and
  native-wrapper users without adding a new feature flag.
- MQTT 5 authentication: Restore the original exhaustive `AuthFailureReason`
  variants. Initial broker refusals retain `ConnectionClosed` lifecycle events;
  typed broker reasons remain available through the nonexhaustive `AuthError`
  and `AuthNoticeError` APIs and connection refusal errors. Native wrappers retain
  their broker-rejection classification, including when failure callbacks panic.
- MQTT v4/v5 and native wrappers: Interleave IPv4/IPv6 TCP candidates while
  preserving the system resolver's preferred family and order within each family.
  Share the 100 ms staggered dialer in `rumqttc-core`; the public
  `default_socket_connect` helper now uses the same policy instead of sequential
  attempts. Drop losing sockets before returning and cancel all pending attempts
  when the dial future is dropped. Fixed nonzero local bind ports retain
  sequential resolver order. DNS still uses the system resolver; this is partial
  Happy Eyeballs support, not a complete RFC 8305 implementation.
  Check already-expired ordered-disconnect deadlines immediately so fast
  connection failures cannot take precedence over a zero-timeout shutdown.

- MQTT v4/v5: Build WebSocket routing and deadline metadata only when invoking
  a request modifier. Avoid context allocations for TCP/TLS and unmodified WS/WSS
  connections, redundant context copies, and proxy configuration copies during
  metadata construction. Preserve modifier metadata and the original attempt deadline.

- MQTT 5: Preserve application-defined redirect session-store scopes, including
  empty scopes for externally scoped stores, without MQTT wire-string restrictions.
  Retain validation of CONNECT fields before applying redirect profiles. Avoid
  copying client IDs into authentication state when no authentication callbacks
  are configured, and reuse the allocation when refreshing callback identities.

- MQTT 5: Move publish budgets and detailed transmission outcomes behind the
  default-off `bounded-publish` feature, forwarded by `rumqttc-next`. Feature-off
  clients retain compact request/notice storage and strict capability admission.
  Native wrappers enable the feature automatically and retain their admission
  guarantees. Existing budget/outcome callers must enable the feature; invalid
  limits now return `ClientBuildError::Config(ConfigError::InvalidPublishBudget)`
  so the original builder-error variants remain compatible. Restore persisted
  replay directly into the pending queue without an intermediate envelope vector.

### Added

- `mqttbytes-c-next` provides a standalone C codec for all MQTT 3.1.1 and
  MQTT 5 packet types. It supports bounded framing, validated packet builders,
  caller-buffer encoding, owned decoding and scoped payload inspection.
  The macOS dylib uses a relocatable `@rpath` install name. Build from the
  checkout until the coordinated codec release reaches crates.io.
  See the [C codec guide](native-wrappers/codec-c/README.md).

- Wrapper-core and C clients can asynchronously approve, delay or stop eligible
  classified retries in MQTT 3.1.1 and MQTT 5. Callbacks receive sanitized
  failure details and retry counts. Timeout or abandonment stops retries.
  Pending decisions and minimum delays apply to one-shot requests. Native
  session recovery, redirects, budgets and shutdown deadlines remain in force.
  The C API is additive. Exhaustive wrapper-core `CommonConfig` literals need
  `retry_decision: None` and `ErrorCode` matches need the new decision outcomes.

- Wrapper-core and C clients can pause automatic reconnects, resume at the
  original backoff deadline, request one waiting retry, and query the pause
  setting. Both MQTT versions support these controls with either retry policy.
  The initial connection, active attempts, retry budgets, and existing C record
  layouts are unchanged. Immediate close takes precedence over pending session
  recovery during a retry wait. Startup recovery cannot queue a one-shot retry
  before the first connection cycle.

- MQTT 5 clients and native wrappers can now defer redirect approval. Rust
  applications enable the optional `async-redirect` feature to use
  `RedirectPolicy::new_async`. Wrapper-core enables this feature and adds
  `RedirectPolicy::Deferred`, and C applications can retain a callback
  completion and submit a decision from a worker. Pending decisions have
  individual deadlines and are cancelled on shutdown. Immediate shutdown
  supersedes ordered shutdown and releases unestablished redirect targets.
  Session recovery retains its pinned route and identity. These guarantees
  also apply if the caller drops the poll during approval. With panic unwinding
  enabled, the Rust client preserves the cancellation outcome even if the
  decision future panics during cleanup. The wrapper stops counting connection
  stability when it receives a redirecting DISCONNECT.
  Existing synchronous registrations and C layouts are unchanged. Exhaustive
  wrapper-core policy matches need an arm for the new variant.

- Rust v4/v5: Add Postcard and Serde publish/subscribe examples.
- Rust v4/v5 clients and the MQTT 5 facade: Add `use-rustls-graviola` for
  [Graviola as the Rustls crypto provider](docs/recipes/tls.md#graviola-as-the-rustls-crypto-provider).
  The feature requires a supported `x86_64` or `aarch64` CPU.
  MQTT 5 SRV redirects report an unsupported Graviola CPU before dialing any target.
  HTTPS proxies report the same error before opening a socket.
  Native wrapper startup and external TLS identity setup report unsupported Graviola CPUs
  as non-retryable TLS configuration errors when a Rust client enables the provider
  in the same application.
- Rust v4/v5 blocking clients: Add `Client::publish_tracked()` and
  `Client::try_publish_tracked()`. Both return a `PublishNotice` on admission.
  Drive the connection independently while waiting for QoS 0 transport flush,
  QoS 1 `PUBACK`, or QoS 2 `PUBCOMP`.
- Wrapper-core/C: expose independently owned first-connection observers with
  repeatable polling, bounded blocking waits, explicit state, selected protocol,
  and raw Session Present. Caller deadlines remain distinct from cached terminal
  errors. Observers preserve startup events, survive client destruction without
  retaining execution/callback ownership, and support optional readiness registration.
  Success is historical and event-backpressure behavior is unchanged. C APIs and
  capability discovery are additive; nonzero waits reject workers and callbacks.

- Native wrappers: optional, disabled-by-default `readiness` support for C host
  event loops. Explicitly owned shared contexts observe events/terminal status,
  MQTT completions, and deferred admissions through bounded registrations and
  constant OS wake resources. POSIX level-triggered descriptors and Windows
  waitable events have separate capability/ownership APIs. Revision acknowledgement,
  pending-observer cancellation ownership, source invalidation, and signal quiescence
  preserve existing MQTT execution and event-backpressure contracts. Existing
  layouts and feature-disabled exports remain compatible. See the
  [C host-loop example](native-wrappers/c/examples/readiness.c) and
  [readiness measurements](native-wrappers/wrapper-core/benches/readiness.md):
  active OS waiting reduces idle polling but exceeds the planned throughput-loss
  gate in the measured workload. Connection observers await TODO46.

- C wrapper: Add bounded deferred admission for publish, subscribe, unsubscribe,
  and detached-token acknowledgements. Owned pending handles support repeatable
  polling/timed observation, cancellation arbitration, and independently owned MQTT
  completions after admission. Per-client defaults bound pending work to 1,024
  requests and 16 MiB charged data, independently of native queues/publish budgets.
  Final observer release requests cancellation; observer timeout never cancels work.
  Dedicated/shared client joining includes pending cleanup. Explicit recovery and
  ordered fences exclude requests still waiting at their admission boundary.
  Existing immediate/tracked admission calls retain their behavior. Apply existing
  blocking-wait restrictions to dedicated execution and its blocking workers. See the
  [deferred admission contract](native-wrappers/c/README.md#deferred-command-admission)
  and [producer example](native-wrappers/c/examples/deferred_admission.c).

- C wrapper: Add owned detached manual-ACK tokens with transfer extraction,
  retain/release, and immediate/tracked acknowledgement APIs including MQTT 5
  reason/properties options. Applications can release incoming publication data
  before deferred work finishes. Tokens share existing single-use, client-bound
  and connection-generation authority without retaining clients or runtimes;
  successful admission consumes all aliases independently of local flush outcome.

- Native C: Add `rumqttc_event_publish_packet_id()` and
  `rumqttc_event_publish_connection_generation()` with explicit presence outputs.
  Observations survive acknowledgement, reconnect, and client destruction for
  the lifetime of the event. Identifiers can be reused within a connection and
  are diagnostic correlation data, not unique message or deduplication keys.
  Acknowledgement still requires an event-bound token; existing C signatures,
  record layouts, ABI version, and loader identity are preserved.

- Native wrappers: Add optional audited structured C logging with explicit retained
  contexts, immutable sink filters, configuration/live placement, opaque client
  identities, typed bounded records and independent copies. Deliver on a bounded
  logging thread independently of MQTT execution; expose loss/failure statistics,
  accepted-prefix flush observers, and retryable teardown that includes callback
  owner destruction. Scoped routing preserves unrelated host instrumentation and
  installs no global subscriber/logger. Add capability reporting, a C example,
  native consumers and concurrency/redaction tests. Enabled by `tracing`; default
  features, existing C layouts/statuses, and JavaScript/Python APIs are unchanged.
  Native source routing is isolated behind the client/core `wrapper-tracing`
  integration feature, enabled by wrapper tracing. Standalone client `tracing`
  and `tracing-log-compat` retain their original event path without routing checks.
  Cargo unifies this integration feature if the same build also enables wrapper tracing.
  Logging join deadlines and zero-time polling include delivery-thread TLS
  destruction and contended observation locks. Each explicit logging context
  also owns one teardown observer to join the delivery worker independently of
  timed callers. Lifecycle coverage tests retry only overload-accounted captures.
  Client finalization tolerates logging TLS already destroyed by host thread exit.
  Flush polling and timed waits observe completion without acquiring the delivery
  queue mutex, including after notification or timeout.
  Pending/timed-out C logging observations publish owned errors when requested,
  without cancelling delivery or teardown. Compatibility records preserve the
  v4 broker's Boolean `raw_session_present` separately from `session_resumed`.

- Native wrappers: Add tracked explicit session abandonment and fresh recovery for running,
  disconnected MQTT v4/v5 clients. Serialize producers and shutdown, retire unfinished native
  work and stale ACK/alias ownership, clear durable state before reconnecting, and retain
  operation-local progress across observer timeout and client destruction. MQTT v4 persistent
  recovery uses clean CONNECT/DISCONNECT followed by persistent CONNECT; MQTT v5 uses transient
  Clean Start with configured expiry. Clear failures are terminal; recovery uses the remaining
  reconnect budget. Add C admissions, completion kind, size-versioned progress and typed failure
  accessors, an operator example and wire/concurrency tests. Existing C records and statuses are
  preserved. Wrapper Rust `Command`/`Completion` and native nonexhaustive `ConnectionError` enums
  gain variants. Ordinary reconnect and JavaScript/Python public APIs are unchanged.

- Native wrappers: Add synchronous owned C diagnostic snapshots with separate
  queue components, full outbound tracking, session/store lifecycle, native
  batching, MQTT 5 redirect/SRV state, and independently dated retry, configuration,
  and optional ordered-shutdown observations. Share immutable native captures
  without queuing driver work; expose capture generation, monotonic ages and
  explicit protocol/feature absence. Reads remain available during network waits,
  event backpressure and termination; snapshots survive client destruction.
  Preserve existing C layouts, tracked diagnostics and language-binding outputs.
  Include a retained-snapshot C example and freshness/backpressure/concurrency tests.
- Native wrappers: Add opt-in classified reconnect policy shared by MQTT v4/v5,
  with exponential backoff, capped full jitter, finite or explicit unlimited
  retry budgets, and reset after stable connectivity. Preserve legacy defaults,
  native replay/session reconciliation, responsive observation/close during
  backoff, and ordered shutdown deadlines and terminal persistence cleanup.
  Add owned C configuration and retry snapshots, sanitized last-error accessors,
  and nonretryable `RECONNECT_EXHAUSTED` details distinct from observer timeout.
  Existing C layouts and statuses are preserved. Rust `CommonConfig` and
  `DiagnosticsSnapshot` gain fields and `ErrorCode` gains a variant; exhaustive
  literals/matches need updating. Include deterministic policy tests, native C
  recovery/exhaustion consumers and a retry example.
  Persistence failures remain terminal even when their nested cause resembles
  a retryable transport failure.
- Native wrappers: Add typed, bounded runtime configuration updates in wrapper-core
  and additive C builders, tracked staging completions, receipts and redacted owned
  snapshots. Apply batching/throttle at safe poll boundaries and coherent broker
  credentials/TLS/network/timeout profiles before the next origin attempt; preserve
  pending polls, retry state and temporary redirect restoration. Stage updates during
  reconnect backoff and finalize their receipts on close. Reject unsupported
  or invalid mixed proposals atomically and redirected-target profile changes.
  Report desired/effective group revisions, supersession, attempt outcomes and
  connection-error revisions. Native v4/v5 event loops expose optional owned
  connection observations. Use zeroizing broker password owners and fresh TLS
  session caches for rotations. Add a C rotation example and broker/TLS/concurrency
  regressions. Idle activation may be indefinitely deferred; controlled reconnect
  remains outside this stage. Existing C record layouts are preserved. Wrapper Rust
  `Command`, `Completion` and `ErrorCode` gain variants; exhaustive matches need updating.
- Native wrappers: Add opt-in, explicitly owned shared execution contexts to
  wrapper-core and the standard C API. Configure client capacity, scheduler
  workers and the blocking pool; retain contexts through configurations and
  clients. Dedicated startup remains the default. Share driver and terminal
  reconciliation across placements, reject callback/worker blocking waits, and
  provide retryable context shutdown/join that waits for runtime and blocking
  work teardown. Add native ownership/unload tests, a mixed-protocol C example,
  and real C/asyncio resource and latency benchmarks. Python execution selection
  is benchmark-only and absent from standard wheels. Wrapper-core's
  `ErrorCode` adds `InvalidState`, and `CompletionWaitOutcome` adds
  `ObservationRejected` for forbidden synchronous waits; exhaustive Rust matches
  need updating. Rejected observers do not finalize or cancel their operation.
- MQTT 5/native wrappers: Add bounded publish admission across native queues,
  replay, protocol state and checkpoint recovery. Wrapper defaults are 1,024
  outstanding publishes and 16 MiB of charged data, with the existing strict
  capability policy preserved. C and wrapper-core can select event-loop validation,
  configure limits and inspect usage. Add structured local publish failure details
  and C `LOCAL_REJECTED` without inventing broker ACKs; previously transmitted
  replay rejection remains ambiguous. Direct native Rust budgets are opt-in.
  Reservations end at native termination; dropping completion observers cannot
  free capacity early. Completed-result storage is outside the admission limits.
  Add an offline publishing example. Existing C record layouts remain unchanged;
  Rust `V5Config`, `ClientError` and `SessionRestoreError` gain fields/variants.
- Native wrappers: Add cancellable deferred TLS verification, identity selection
  and signing through owned async Rust traits and retained C completion tokens.
  Keep the driver responsive during pending host work while Rustls handshakes
  run on cancellable workers. Preserve original connection deadlines, standard
  authentication/pins and external signature proof; reject stale answers and
  retain owners through cancelled tokens. Add bounded operations, abandonment
  failures, capability bits, native consumers and a deferred EVP signer example.
  Existing synchronous APIs and C records are preserved. Wrapper-core adds
  `TlsConfig::async_verifier` and `TlsClientIdentity::ExternalAsync`; exhaustive
  Rust literals and matches need updating.
- Native wrappers: Add disabled-by-default `ordered-shutdown` support in
  wrapper-core and C, with separately named nonblocking/tracked admissions,
  finite deadlines, copied MQTT 5 DISCONNECT properties, capability reporting,
  typed failures and an additive size-versioned diagnostics accessor. Native
  notices govern collective publish completion and DISCONNECT flush; matching
  closers retain the original deadline and use independent observer/join budgets.
  Preserve persistent-session recovery and terminal persistence polling after
  timeout; explicit immediate close supersedes unresolved fences. Existing C
  layouts, ordinary close policies and Python/JavaScript public APIs are retained.
  Wrapper Rust enums gain variants and diagnostics gains an optional field;
  exhaustive matches/literals require updates. Native notices expose immutable
  admitted fence sequence/deadline metadata. Include concurrent native consumers,
  lifecycle regressions, an example and release benchmark evidence.
- Native wrappers: Add owned synchronous MQTT 5 application redirect authorities
  and retained C request snapshots. Approve an advertised target with independent
  transport/TLS, identity, supplied CONNECT credentials, authentication-authority
  and network-credential reuse decisions. Explicit scoped session reuse acquires
  exact checkpoint-key leases before applying a profile and preserves native
  session reconciliation, temporary restoration and permanent-move ownership.
  Add redacted typed policy failures, selected-reference observations, a finite
  decision budget and a runnable C example. Synchronous callbacks cannot be
  preempted. There is no chain-wide deadline.
  Native authentication contexts now include effective/broker-assigned client IDs;
  exhaustive Rust context/event/diagnostic literals and error matches need updating.
- Native wrappers: Complete advanced TLS profiles with ordered Rustls cipher
  selection, explicit SNI and resumption policy, supplemental verification and
  externally selected/signed client identities. Owned synchronous C registrations
  retain host state across profiles, clients and handshakes without importing
  private keys. Validate returned signatures against the selected certificate;
  preserve standard trust/name/signature checks and pins. Fresh handshake state
  prevents callback failures from becoming anonymous TLS, and typed stage/reason/
  layer details distinguish terminal failures from timeouts/transient failures.
  Forward the original connection deadline through broker, proxy and redirect
  TLS. Add provider algorithm queries, native RSA-PSS/ECDSA TLS/WSS consumers and
  an optional OpenSSL EVP example; the Rustls production wrapper does not link
  OpenSSL. Existing C layouts and loader identity remain unchanged. Rust client
  `TlsConfiguration` gains a connector variant; exhaustive matches need updating.
- Native wrappers: Retain terminal broker acknowledgement details in shared
  immutable wrapper-core outcomes and additive C completion accessors, including
  rejected publishes, exact reason codes, identifiers, ordered filter results,
  Reason String presence, duplicate User Properties, and recovered QoS 2 outcomes.
  Borrowed C views survive client destruction; existing copy helpers provide
  caller-owned strings. Preserve legacy classification and Python/JavaScript
  result APIs. Intermediate QoS packets remain internal and diagnostic property
  contents are omitted from Debug, automatic logs, and formatted errors.
- Native wrappers: Add MQTT 5 manual PUBACK/PUBREC contents through wrapper-core
  acknowledgement options and additive nonblocking/tracked C APIs. Preserve
  Reason String presence and ordered duplicate User Properties; validate client
  reason codes and generation-bound negotiated packet limits before consuming
  tokens. Failed admission restores the original default ACK for retry. Negative
  ACK completions retain local flush semantics; publications remain readable.
- Native wrappers: Add immutable owned C TLS profiles with explicit version
  restrictions, combined platform/supplied roots, leaf-certificate and SPKI
  SHA-256 pinning, and per-backend capability queries. Apply profiles independently
  to broker TLS/WSS, HTTPS proxies and MQTT 5 redirects. Rustls pins supplement
  standard certificate/name/signature validation and disable TLS resumption so
  every reconnect revalidates the certificate. Native TLS rejects pins and
  unsupported version policies before networking. Add an opt-in `tls12` feature
  for Rustls TLS 1.2 policy support without changing default feature selection,
  a C profile example, native consumers and rotation tests. Existing C records
  and loader identity are preserved; wrapper-core adds defaulted `TlsConfig`
  fields requiring updates to exhaustive Rust literals.
- Native wrappers: Add owned asynchronous WebSocket handshake preparation for
  both MQTT versions and WS/WSS, with a retained C registration, borrowed request
  snapshot, owned response builders, capability bit and typed failure detail.
  Apply static headers before each dynamic callback; support path/query edits,
  explicit HTTP authority overrides, and byte-valued headers. Authority setters
  synchronize URI and Host while preserving configured TCP/proxy routing, TLS
  SNI and certificate verification; protect upgrade fields and generic Host
  edits. Bound requests, responses and deferred work by explicit limits and the native
  connection deadline; reject stale completions and isolate redirects. Include
  reconnect signing fixtures and a portable token refresh example. Wrapper-core
  adds defaulted `CommonConfig::websocket_handshake`; exhaustive Rust struct
  literals need updating.
- Native WebSocket request modifiers: Expose configured broker, dial target,
  TLS authority and connection deadline through `WebSocketRequestContext` in
  the request's HTTP extensions for both protocols.
- Native wrappers: Add owned asynchronous custom transport connectors for both
  MQTT versions, including the C registration/stream/completion API and transport
  capability/error detail. Preserve native proxy, TLS and WebSocket composition
  for base streams; validate established streams, socket settings and exact
  attempt deadlines. Bound buffers and retained C operations, cancel deferred
  work, reject stale results, and retain independent owners through teardown.
  Include portable C socket/tunnel examples and native lifecycle/composition
  fixtures. Wrapper-core adds defaulted `CommonConfig::connector`; exhaustive
  Rust struct literals need updating.
- Native client socket connectors: Expose the connection attempt's absolute
  deadline and requested socket tuning through `NetworkOptions` getters.
- Rust transports: Add `TerminalTransportError` to retain original I/O errors
  and stop MQTT 5 SRV candidate fallback when a connector or stream cannot retry.
- Rust v4/v5 clients: Add `ProtocolCompatibility` as the home for deliberate
  interoperability exceptions. MQTT 3.1.1 gains opt-in
  `SessionPresentMismatchPolicy::AcceptAsClean` for successful clean-session
  CONNACK with invalid Session Present=true. Reset local session state and clear
  the current durable checkpoint before success while preserving the raw packet.
  Strict rejection remains the default. MQTT 5's existing broker-only policy
  moves under the same boundary with its original APIs and restrictions retained.
- Client and native-wrapper diagnostics: Expose raw CONNACK Session Present,
  effective session resume, and committed compatibility recovery separately.
  Add v4 configuration support to wrapper-core, C, JavaScript, and Python without
  changing existing C event or diagnostics record layouts. Wrapper-core adds
  defaulted Rust config/snapshot fields; exhaustive struct literals need updating.

### Fixed

- Wrapper-core and C file session stores now charge longer canonical root
  paths against the context byte limit. If resolving an alias exceeds the
  budget, the open operation reports a resource error before creating the
  protocol namespace.
- Native wrappers limit nested connection error inspection to 16 levels per
  walk. Cyclic or excessively deep sources can no longer cause unbounded
  recursion during failure mapping or retry classification. If the wrapper
  cannot rule out a terminal callback failure within that limit, it stops
  reconnecting and preserves the available diagnostic details.
- Wrapper-core and C clients preserve discarded MQTT operations' individual
  reset results when checkpoint clearing fails or the retry budget runs out.
  MQTT 5 reauthentication discarded by a session reset reports the new
  `AuthFailure::SessionReset` variant (`RUMQTTC_AUTH_FAILURE_SESSION_RESET`
  in C). Rust wrapper-core users matching `AuthFailure` exhaustively need
  to handle this variant.
- Wrapper-core and C clients reject retry replies once ordered shutdown
  resolves, including while the final checkpoint is pending. A rejected
  publish can release a payload whose destructor completes or drops a retry
  responder without deadlocking admission. Rust responders moved out of
  their `Arc` retain their one-shot reply and abandonment behavior. Deferred
  replies use the same monotonic clock as the driver, so a caller's paused
  or advanced Tokio clock cannot shorten a delay or expire a live decision.
- MQTT 3.1.1 and MQTT 5 close managed request channels before draining
  them at shutdown. Blocked senders wake with their unsent requests. Ordinary
  zero-capacity channels let the driver accept an already waiting sender
  even under continuous incoming traffic. Ordinary buffered channels give
  each freed slot to the oldest waiting sender before accepting new sends.
  Each handoff wakes only the matched sender. Closing the channel still
  wakes all waiting senders. Returning their requests takes linear time
  regardless of wake order. Managed channel `Debug` output omits request
  contents, including queued payloads. Empty lanes release oversized
  buffers used by blocked senders.
- After flushing a graceful DISCONNECT, both Rust clients release the
  transport and stay disconnected even if the session-store operation
  fails or the caller cancels the poll during persistence. After cancellation,
  the next poll can still deliver the flushed `Outgoing::Disconnect` event.
- Rust MQTT 3.1.1 and MQTT 5 clients now release the transport on successful
  ordered, graceful, and immediate disconnects, even when the application
  retains the event loop. Diagnostics clear the active connection and its
  CONNACK details before an ordered shutdown notice reports success.
  Native clients keep staged connection profiles inactive during terminal
  cleanup after the socket closes.
- MQTT 5 native wrappers reject PUBLISH packets whose Remaining Length exceeds
  268,435,455 bytes before admission under either policy. C callers receive
  `RUMQTTC_INVALID_ARGUMENT` with `COMMAND_INVALID` even when the configured
  publish budget would allow the packet.
- Rust MQTT 5 builds with `auth-scram` no longer pull in `scram-rs` as an
  unused library dependency. The feature still enables both SCRAM examples.
- Rust MQTT 3.1.1 and MQTT 5 clients now treat an omitted `client_id` in
  `MqttOptions::parse_url` and `TryFrom<url::Url>` as an empty ID. Applications
  can call `set_client_id` after parsing. MQTT 3.1.1 URLs with
  `clean_session=false` still require a nonempty ID.
- Rust MQTT 5 preserves the original session across redirects that resume it
  before an isolated target fails. A temporary target that starts fresh can
  no longer transfer its pending work to the origin through rollback or a
  shared checkpoint.
- MQTT 5: Standalone property readers return `InsufficientBytes(1)` without
  consuming input when the Property Length prefix is incomplete.
- MQTT 5: Clear stale checkpoints directly when the broker starts a fresh
  session and report `SessionReset` if ordered shutdown loses pending replay.
  On resume, save the filtered checkpoint with the negotiated expiry and
  replay its requests before work queued during CONNECT, including ordered
  shutdown. Worker-backed stores can use `SessionStore::save_shared` with
  the `owned-session-store` feature to reuse loaded payloads.
- MQTT 5: Keep failed checkpoint clears scoped to their store and key across
  redirects. Release the failed target's publish reservations before restoring
  the origin and keep bounded publish admission closed while reloading it.
- MQTT 5: Prevent pending requests from crossing client IDs, store scopes, or
  store instances on reconnect, including after a cancelled CONNECT. Retire
  requests in both channels and release their publish reservations before
  loading the replacement checkpoint. A pending redirect can no longer
  overwrite a newly selected store with the previous session's checkpoint.
  Rolling back a redirect chain restores only work owned by the original session.
- MQTT 5: After an explicit reset on a live connection, reuse successfully
  checkpointed work on reconnect so each publish is replayed and charged
  against the publish budget only once.
- MQTT 5: Fail ordered shutdown with `SessionReset` when an identity change
  discards queued publishes or a retry loses any previously observed publish
  after a cancelled CONNECT. Record discarded publish failures even before
  shutdown is requested. Broker-only resumption no longer saves a partial
  checkpoint that could authorize a later strict resume.
- MQTT 5: Ordered shutdown remembers lost publishes from filtered checkpoints,
  even when the loss precedes the shutdown request. A failed redirect no longer
  counts origin replay as lost when it is restored and acknowledged. Retries
  detect replacement publishes that reuse an identifier and allow QoS 2
  PUBLISH to advance to PUBREL.
- MQTT 5: Keep negotiated publish limits and established topic aliases when
  resetting a session after replacing its store on a live connection.
  A redirect before session acceptance preserves replay obligations even
  when CONNECT requests zero expiry or omits it.
- MQTT 5: Close the transport when a fresh CONNACK fails ordered shutdown.
  Discard expired replay and clear its checkpoint if a zero-expiry resume
  fails or is cancelled during persistence, replay validation or authentication.
  Redirect rollback keeps cleanup scoped to the failed target.
- MQTT 5: Add allocator-free `DisconnectRef::compact_encoded_len` and
  `DisconnectRef::encode_compact` for reason-only DISCONNECT packets.
- MQTT 5: Preserve the Rust and native authentication error when the broker sends
  AUTH Success or Re-authenticate before CONNACK, including when the Authentication
  Method is missing or duplicated. The authenticator still receives the protocol
  failure and the broker receives DISCONNECT with reason 0x82.
- MQTT 5: Send a reason-only DISCONNECT when the broker permits only three bytes.
  Account for removal of an existing Topic Alias when computing the minimum
  PUBLISH size.
- MQTT 5: Reject invalid SUBSCRIBE and UNSUBSCRIBE properties before tracking
  requests. Remove invalid subscription filters and properties from restored
  checkpoints before replay.
- MQTT 5: Report duplicate AUTH properties as authentication protocol failures.
- MQTT 5: Notify the authenticator when session reconciliation fails after
  CONNACK. The event loop still returns the original session error.
- MQTT 5: Preserve replay and its packet identifier when a resumed connection
  cannot carry the PUBLISH. Reject a resumed connection if its Maximum QoS or
  Retain Available setting prevents replay of an unfinished QoS 2 PUBLISH.
- MQTT 5: Size replayed PUBLISH packets after choosing the Topic Alias for the
  resumed connection.
- MQTT 5: Validate restored PUBLISH entries and check replay limits before
  copying payloads. Report unexpected AUTH packets during CONNECT as protocol
  errors to the authenticator.
- MQTT 5: Accept AUTH Success with an explicit zero Property Length in the codec.
- MQTT 5: Filter unencodable QoS 1 publishes before charging replay capacity.
  An invalid QoS 2 PUBLISH now preserves the checkpoint and prevents resuming
  the broker session with `SessionRestoreError::UnreplayableQoS2Publish`.
  A fresh broker session clears the old checkpoint.
- MQTT 5: Report AUTH packets missing Property Length as malformed.
- MQTT 3.1.1 and MQTT 5: Standalone packet readers reject a mismatched packet
  type before decoding or allocating its body.
- MQTT 5: Reject invalid PUBLISH topic bytes and CONNACK flags before
  decoding properties.
- MQTT 3.1.1: Reject invalid outbound subscription filters before tracking requests
  and discard invalid requests recovered from a previous session.
- Decode standalone MQTT 3.1.1 SUBSCRIBE packets and MQTT 5 property sections
  in one pass.
- MQTT 3.1.1: Reject impossible CONNACK and fixed-length acknowledgement
  lengths before buffering their bodies.
- Preserve exhaustive matching on `mqttbytes_core::primitives::Error`.
  Checked cursors expose a separate error type for capacity and overflow.
- MQTT 5: Encode owned AUTH Success with empty properties as the compact
  two-byte packet and use that size for outgoing limits.
- MQTT 5: Reduce owned CONNECT and CONNACK encoding overhead with direct
  validation of typed handshake properties.
- MQTT 5: Report `ProtocolError` in authentication notices and lifecycle
  events when a broker AUTH property section lacks an Authentication Method.
- `rumqttc-wrapper-core`: Use the selected MQTT version's filter rules for
  deferred subscriptions and unsubscriptions, so MQTT 3.1.1 can use literal
  filters such as `$share/sensor`.
- Rust MQTT 3.1.1 and MQTT 5 clients preserve PUBLISH send order and keep PUBRELs
  in PUBREC receipt order across partial reconnect replay and session checkpoints.
  On resume, older PUBRELs go out before a QoS 2 PUBLISH can trigger a newer one.
  Discarding queued PUBRELs clears their replay markers in linear time while
  keeping their packet IDs reserved for the session.
- Rust MQTT 3.1.1 and MQTT 5 use compact delivery identities to reject stale
  manual ACKs after packet ID reuse. `prepare_delivery_ack` creates an opaque
  ACK handle that can outlive the received PUBLISH. ACK tracking follows the
  event loop across public state replacement. Applications can resubmit ACKs
  for outstanding QoS 2 deliveries when the session resumes. Pending ACKs
  retain no topic bytes. Raw manual ACKs require a matching delivery in the
  adopted state at submission. Use a delivery-bound ACK before polling a
  replacement state or a direct receive. Topic and payload edits preserve
  the receipt. Explicitly completing a PUBACK or PUBREC through `MqttState`
  retires the delivery handle even during concurrent state replacement or
  MQTT 5 redirect rollback. A direct redelivery on another copy gets a
  fresh handle after completion. Only the state that processes a successful
  PUBREC advances to the stage awaiting PUBREL.
  Automatic replies on a detached copy leave the live handle valid.
  Retained clients release receipt storage when the driver exits.
  Loading a checkpoint invalidates earlier local handles. Oversized receipt
  tables release storage on session reset or after 30 seconds empty.
  After an isolated redirect rolls back, MQTT 5 preserves pending QoS 2
  handles if the origin or an approved redirect target resumes that session.
- Rust MQTT 5 keeps subscription requests collected during a session-preserving
  redirect behind the existing replay backlog. Fresh subscription requests skip
  the replay delay once the target confirms session resumption and they reach
  the front of the queue. Ordered shutdown can still flush DISCONNECT after a
  fresh CONNACK when only unsent redirect controls are discarded. An ordered
  shutdown admitted during the redirect policy callback blocks the redirect.
  An immediate disconnect supersedes it, an expired deadline reports
  `DisconnectTimeout`, and a live fence reports `Redirected`.
- Rust MQTT 3.1.1 and MQTT 5 clients retain progress towards the pending-request
  throttle deadline while processing incoming packets and keepalive events.
  Control admission and batch filling yield to network and keepalive polling
  when the next pending request is still throttled. Immediate replay also
  yields cooperatively when admitting large backlogs of blocked publishes. Replay
  batches also give waiting controls a turn before taking fresh publishes.
  Controls can be admitted during replay at any throttle setting. A graceful
  disconnect stays ahead of publishes submitted while it waits for replay.
  Eligible buffered publishes are admitted in bounded chunks and keep their
  place when replay fills the send window.
  Large replay backlogs yield even when polled outside a Tokio task.

- Rust MQTT 5 client: Pack outstanding QoS 1 and QoS 2 publishes into compact
  storage indexed by packet ID. Idle and QoS 0-only clients allocate no publish
  records, and record storage grows with the number of outstanding publishes.
  Release the active PUBREL bitmap during reconnect cleanup and the replay
  bitmap once its queue drains.

- Rust MQTT 5: Roll back publish-budget reservations on ordered shutdown
  rejection without waking admission waiters.

- Wrapper development: Flush the private TLS prototype's generated ciphertext
  through the serialized lower writer so buffered streams can complete handshakes
  and deliver TLS control output. Wait for the final handshake flush before
  returning success, and propagate flush failures and establishment timeouts.

- Wrapper readiness: Preserve event-source invalidation when consumer destruction
  races collection and acknowledgement, including before the first enqueue hook.
  Run Rust collection visitors without the registration-table lock so visitors
  can acknowledge, deregister, or close their context. Closing stops further
  visits; nested and concurrent collection remain rejected.
- Wrapper event observation: cancelling an asynchronous terminal wait no longer
  marks terminal status consumed before receiving it, preserving later observation
  and optional host readiness.
- Native wrappers: Preserve authentication failure reasons from earlier connection
  attempts when a later CONNECT receives a refused CONNACK. Classify only the
  refused exchange's lifecycle failure as `BrokerRejected`.
- MQTT 5: Apply final CONNACK verification's original connection deadline only
  to an active asynchronous authentication exchange. Slow post-CONNACK store
  reconciliation no longer rejects ordinary, raw-AUTH, or synchronous-authenticator
  connections. Preserve transport/handshake timeouts and async authentication deadlines.

- Rust v4/v5 clients: Avoid connection deadline overflow panics for extremely
  large timeouts. Use Tokio's far-future fallback while preserving the shared
  attempt deadline passed to socket, TLS, and WebSocket connectors.
- MQTT v4/v5: Keep WebSocket request-context test helpers inside each client
  package so published source packages include the modules needed by their
  WebSocket integration tests.
- Rust clients: Make explicit managed-owner session recovery opt-in through the
  `session-recovery` Cargo feature in the core, v4/v5 clients, and MQTT 5 facade.
  Default builds compile out recovery state, allocations, identity copies, mutex
  operations, poll checks, and recovery-only APIs/error variants. Native wrappers
  explicitly enable the feature to preserve their recovery behavior. Ordinary
  reconnect and session persistence remain available without it.
- C wrapper: Keep structured native and wrapper ordered-shutdown diagnostic
  records absent when the C crate feature is disabled, including builds that
  independently enable ordered shutdown in wrapper-core. Match group availability
  and advertised library capabilities while preserving output initialization.
- Native wrappers: Resolve queued and preparing configuration requests before
  graceful or ordered shutdown drains completions, preventing MQTT v4/v5 shutdown
  from waiting on its own configuration senders. Detached preparation remains
  tracked through owner cleanup before client teardown completes.
- Native wrappers: Retire origin profiles immediately after permanent-target
  connection success, before event delivery. A full event queue no longer delays
  secret-owner release or changes `UnavailableAfterRedirect` receipts to
  `ClosedBeforeActivation` when delivery fails.
- Native wrappers: Keep runtime profile preparation tracked through destruction
  of captured inputs and discarded results, so shared-client teardown waits for
  TLS-owner release callbacks to finish.
- Native wrappers: Release obsolete origin declarations after successful permanent
  redirects, including staged credentials, TLS secrets and callback registrations.
  Preserve redacted snapshot history and tuning updates on the permanent target.
- Native wrappers: Release retired startup credentials and TLS callback owners
  after runtime profile rotation with custom connectors. Connector closures retain
  only connector/request metadata, allowing obsolete security owners to be released
  once their connection work ends.
- Native wrappers: Retire staged origin connection profiles only after a successful
  MQTT 5 permanent-target attempt. A preceding origin success no longer retires
  rotations while the target handshake is pending or when the move fails or is cancelled.
- Native wrappers: Attribute connection failures to their connection phase rather
  than the latest attempt snapshot. MQTT 5 redirected SRV lookup failures no longer
  inherit a preceding origin configuration revision after origin restoration.
- Native wrappers: Terminate failed MQTT v4/v5 session abandonment with the
  original error, retaining incomplete progress instead of retrying establishment
  before transport teardown and checkpoint clearing have committed.
- Native wrappers: Preserve terminal transport and classified failures from MQTT
  v4/v5 polls overtaken by session recovery, before abandonment or checkpoint
  clearing. Propagate failed recovery-candidate DISCONNECT writes and flushes to
  graceful shutdown instead of reporting successful closure.
- Native wrappers: Preserve disconnect and retry bookkeeping when recovery is
  admitted during connection-loss checkpointing, including remaining budgets,
  backoff and immediate shutdown cancellation for MQTT v4/v5. Retire MQTT 5
  recovery candidates with committed shutdown reasons and properties; honor
  session expiry in durable cleanup and report persistence failures.
- Native wrappers: Refresh MQTT 5 disconnected recovery identity after accepting
  a redirect profile, so recovery before the target handshake uses its client ID
  and store scope. Keep already admitted recovery identities pinned.
- Native wrappers: Resolve accepted MQTT 5 SRV redirects before fresh recovery
  handshakes, and refresh disconnected recovery identity when a temporary redirect
  restores its origin. Preserve admitted recovery pins and shutdown checks.
- Native wrappers: Bound MQTT 5 completion-registration and ready-result batches
  before polling MQTT, so sustained overlapping reauthentication traffic cannot
  indefinitely postpone network progress, authentication deadlines or shutdown.
- MQTT 5: Gate publish admission for every fresh session-store load, including
  public client-ID or store-scope changes between connections. Keep recovery
  gated across cancelled or failed loads until checkpoint restoration succeeds.
- MQTT 5: Wake managed publishers when a zero-capacity request receiver becomes
  ready, including after a cancelled receive. Rearm publish recovery admission
  before redirects change persistent session scope or client identity so new
  submissions cannot consume capacity needed by the target checkpoint.
- Native wrappers: End MQTT 5 stability tracking when broker DISCONNECT is
  observed, before blocked event delivery or deferred native cleanup. Event
  backpressure cannot reset the retry budget or backoff after a short connection;
  connections that already earned a stability reset retain it.
- Native wrappers: Preserve the initial connection and queued operation drain
  when graceful shutdown is admitted before the driver's first poll, under both
  legacy and classified reconnect policies. Failed cycles during graceful
  shutdown still terminate without retrying.
- Native wrappers: Retry typed SOCKS availability failures under classified
  reconnect policy, including refused connections and unreachable hosts or
  networks, subject to the configured budget. Authentication, ruleset and
  protocol failures remain terminal.
- Native wrappers: Classify WebSocket errors retained inside stream I/O errors
  before applying generic reconnect eligibility. Under classified policy,
  malformed WS/WSS frames terminate both MQTT drivers; normal closure and EOF
  without a WebSocket closing handshake remain retryable. Legacy retry
  decisions are preserved.
- Native wrappers: Preserve deferred TLS future destruction panics during
  cancellation as terminal callback failures in both MQTT drivers, including
  broker, proxy and redirect TLS. Fail pending operations and shutdown instead
  of emitting successful shutdown. Graceful-close timeout also checks failures
  after dropping the backend future, preserving the failed lifecycle and typed
  errors for pending operations; its admitted close operation retains its timeout.
  Immediate close retains and returns its tracked shutdown failure to concurrent
  and repeated callers; joining still reports thread teardown. Keep failures
  isolated between shared-profile clients.
- Native wrappers: Preserve ordered shutdown's admission protocol, connection
  phase, generation and operation ID in cached and observed completion failures,
  including the C error accessors, without replacing more specific failure
  context.
- Native wrapper validation: Cover TLS-profile and capability APIs with NULL
  error outputs on success and failure. Resolve strict pedantic/nursery lint
  warnings and make CI lint checks read-only across the wrapper workspace.
- The MQTT 5 Rust API documentation and `async_manual_acks_v5` example now use
  `Success` for accepted publications. Only the server can send
  `NoMatchingSubscribers`.
- Wrapper ACK reservation rollback no longer restores a token invalidated by
  a connection change.
- Native C examples: Mark the WebSocket token example as skipped in CTest when
  WebSocket callbacks are unavailable, preserving argument-validation failures.
- Native wrappers: Preserve typed WebSocket handshake destructor failures when
  shutdown cancels pending work, including failures of outstanding operations.
- MQTT v4/v5: Keep IPv6 dial targets bracketed in WebSocket handshake snapshots
  and consistent with direct and proxy connector addresses. Correct direct
  IPv6 socket address formatting in v4 as well.
- Benchmark validation: Include the failing matched client's validity flags and
  delivery/completion counters in CI errors, and retain synthetic/WebSocket
  validation reports as artifacts. Keep invalid runs failing validation.
- MQTT 5 custom transports: Stop SRV fallback immediately on terminal failures,
  including failures during composed TLS setup. Preserve both redirect and typed
  transport failure details in wrapper terminal events, pending operations and
  first-connection observers. Retryable candidate failures still allow fallback.
- Native TLS: Preserve original stream errors through handshakes independently
  of platform TLS error sources, including Schannel on Windows. Custom transport
  failures retain their typed classification so terminal failures stop both
  wrapper drivers and resolve pending operations instead of reconnecting.
- Native wrappers: Stop both protocol drivers on terminal custom transport
  failures, resolve pending operations and connection observers with the typed
  error, and preserve reconnects for retryable failures. Preserve the MQTT 5
  framing error source so stream failures retain their transport classification.
- Native TLS: Handle asynchronous underlying flushes through the platform BIO
  read boundary, avoiding false handshake failure on buffered custom streams.
  Outer flush and shutdown still wait for real output completion.
- Native C examples: Enable MSVC C11 atomics when building the session-store
  example, matching its callback ownership checks.
- Native-wrapper MQTT 5 reauthentication: Reject an overlapping request with
  `Overlapping` and delivery status `NotAdmitted` without sending another AUTH
  or interrupting the active exchange. The tracked request retains its own
  operation ID and terminal result; admission becomes available again when the
  active exchange completes or is cancelled.
- MQTT 5 authentication: Deliver the active reauthentication's `Failed` event
  with `ConnectionClosed` before reporting transport loss and reconnecting.
  Preserve the tracked failure and notify the authenticator exactly once.
- Native-wrapper teardown: Release queued completion futures and diagnostics
  after driver failure by avoiding ownership cycles in the operation registry.
  Release empty session-store lease bookkeeping after the final client exits.
- C client destruction: Preserve an admitted MQTT 5 DISCONNECT payload during
  cleanup, including after graceful close and immediate escalation. Join the
  driver before consuming the handle; timeouts still leave it valid for retry.
- MQTT 5 AUTH codec: Reject repeated Authentication Method, Authentication Data,
  and Reason String properties, values crossing the declared property length,
  and trailing packet bytes. Preserve repeated User Properties in wire order.
- MQTT 3.1.1 ordered shutdown: Fail fences with `SessionReset` when fresh-session
  recovery discards scheduled or live protocol work, as well as pending replay.
- MQTT 5 authentication: Fail and reset the initial exchange when a synchronous
  or asynchronous Start callback returns a mismatched authentication method.
  Record native exchange timeouts before cancelling a pending session-store save
  so failure callbacks receive `Timeout` consistently with events and notices.
- Native MQTT 5 authentication: Notify the authority once with `ConnectionClosed`
  when immediate close cancels initial authentication, including pending Start,
  Continue, and final verification callbacks. Preserve typed authentication panic
  failures if cancellation or its failure notification panics.
- MQTT 5 authentication: Fail the exchange and close the connection when a poll
  is cancelled during asynchronous reauthentication, resolving tracked notices
  and preserving queued events before cleanup. Pass structured CONNACK refusal
  and broker DISCONNECT reasons to authentication failure callbacks so native
  hosts distinguish broker rejection from transport loss.
- MQTT 5 asynchronous authentication: Keep final CONNACK verification within the
  original connection deadline, including callbacks that return immediately ready
  after the budget expires, before committing authentication success. Reject
  native callback results that arrive after the exchange deadline, including
  immediately ready responses, and contain host future destruction panics on
  completion, timeout, and cancellation as redacted authentication failures.
- MQTT 5 asynchronous reauthentication: Preserve broker AUTH details and queued
  Continue/Failed events when a callback rejects, panics, or times out. Deliver
  these events and preceding broker packets before native-driver termination,
  with Rust connection cleanup deferred until the queued events are consumed.
- MQTT 5 redirects: Preserve attempt, visited-endpoint, and SRV candidate
  diagnostics when a followed connection fails and when a resolved SRV target
  connects, including ServerMoved redirects that reset their connection state.
- MQTT 5 asynchronous authentication: Cancel a pending callback during immediate
  native-wrapper close, retain broker AUTH details when a continuation fails,
  forward callback-supplied CONNECT User Properties, and validate CONNACK
  capabilities before reporting authentication success.
- MQTT 5 asynchronous authentication: Preserve consumed AUTH challenges across
  request and keepalive arbitration, reject initial AUTH Success before CONNACK,
  and contain panics during future polling without printing authentication data.
- C wrapper: Restore TCP transport when a TCP broker replaces a Unix broker,
  so the resulting configuration can connect without an extra transport setter.
- C wrapper: Make the advertised native TLS backend selectable through new
  size-versioned TLS/WSS options with explicit trust and identity records.
  Legacy PEM setters continue to select Rustls and now reject native-TLS-only
  builds at the setter instead of failing at client start.
- Native wrapper core: Enforce graceful-close deadlines while a session-store
  callback or connection attempt is pending, with bounded driver cleanup and
  terminal completion of admitted work. Classify proxy connection failures as
  network errors instead of MQTT protocol errors.
- Rust v4/v5 clients: Keep raw connection errors out of lifecycle tracing and
  tracing-to-log fallback output. Broker redirect URLs, header values, and host
  callback text remain available through returned errors and structured events
  without being copied into automatic lifecycle traces.
- Rust v5 client: Redact authentication data in legacy AUTH debug logs, including
  SCRAM nonces and proofs when tracing uses the log compatibility feature.
- Native wrapper core: Return startup errors safely from async callers, including
  TLS construction and driver-thread spawn failures. Preserve broker packet order
  when a batch contains PUBLISH followed by DISCONNECT.
- Rust v5 client: Deliver queued broker DISCONNECT and authentication-failure
  events before connection cleanup returns the terminal disconnect error.
- Native wrapper core: Reject caller-supplied reauthentication properties when
  the configured authenticator or SCRAM mechanism owns the exchange, preventing
  stateful authenticator output from being silently discarded.
- Rust v5 client: Invoke the authenticator's success callback with CONNACK
  authentication properties before completing an initial enhanced exchange.
  A mechanism can now reject an invalid server proof before connection success.
- Rust v5 client: Preserve ordered shutdown after recoverable connection timeouts
  for persistent sessions, allowing another connection attempt within the original
  ordered deadline while retaining the terminal DISCONNECT flush guard.
- Rust v5 client: Ordered shutdown now accounts for queued publishes discarded
  during replay cleanup because their topic alias mapping is unavailable, including
  untracked publishes.
- Rust v4 client: Preserve ordered-shutdown reconnection after connection and
  pre-DISCONNECT flush timeouts when the persistent session's work is replayable.
  The original ordered deadline and terminal DISCONNECT flush guard still apply.
- Rust v4/v5 clients: Reduce ordered-shutdown bookkeeping overhead without a
  second client mode. Admission uses lane-local wakeups and uncontended fast
  paths; pre-fence lifecycle reads and successful publish accounting avoid their
  former mutexes. The shared core no longer depends on Flume for error types.
  Managed clients still maintain admission ordering and publish observations
  before shutdown; no performance-parity claim is made without benchmarks.
- `rumqttc` for Python: Allow bounded shutdown to join an already-started native
  driver after panic containment, releasing its channels and pending operations
  before interpreter teardown.
- Native wrappers: Reconcile an MQTT graceful-disconnect deadline as a timed-out
  operation followed by immediate closure, so terminal events no longer race
  between `Closed` and `DriverError`. Harden cross-platform lifecycle checks and
  sanitizer setup against scheduler latency and host process limits.
- Native wrapper core: Keep reauthentication and MQTT 5 session-expiry admission
  synchronized while entering and leaving isolated redirect targets.
- Native wrapper core: Enforce the authentication exchange deadline across
  asynchronous callbacks and waits for broker packets. Timeout cancels retained
  C completions and delivers authentication failure events before driver termination.

### Added
- C wrapper: Add deferred raw MQTT 5 authentication callbacks with retained
  completions, repeated reauthentication, owned broker AUTH event properties,
  and redirect decision and attempt metadata through additive accessors.
- Native wrappers: Expose AWS-LC and Ring choices through wrapper core and C
  feature flags; wrapper core also supports an externally supplied Rustls
  provider for Rust hosts. C forwards
  `tracing-log-compat` and adds `proxy` as an alias for HTTP and SOCKS5 support.
- C wrapper: Add asynchronous durable-session store callbacks with retained
  completion handles, copied scope, checkpoint limits, and MQTT 5 resume policy.
- C wrapper: Reject oversized loaded checkpoints before copying callback memory.
- C wrapper: Add fixed MQTT 5 redirect policy, reauthentication admission,
  custom asynchronous DNS SRV callbacks, optional SCRAM configuration, selected rich-event accessors, and typed
  store/authentication/redirect errors.
- C wrapper: Add versioned HTTP, HTTPS, and SOCKS5 proxy configuration with
  separate proxy TLS, remote broker DNS, copied credentials, and a clear setter.
- C wrapper: Add a loaded-library capability query and structured error context;
  copied Last Will and MQTT 5
  CONNECT property records; packet, batching, inflight, and alias controls;
  Unix socket endpoints; ordered WebSocket header edits; portable TCP
  network setters; and MQTT 5 graceful/immediate close options. The existing C
  ABI version and exported signatures remain unchanged.
- Native wrapper core: Deterministic parity coverage for mixed durable recovery,
  runtime limits, aliases, authentication, redirect isolation, proxy/TLS/WebSocket
  composition, Unix sockets, network controls, close races, and secret redaction.
- Native wrapper core: Add owned wills, CONNECT properties, packet-limit modes,
  batching, inflight controls, retransmission throttling, topic-alias policies,
  Unix targets, declarative WebSocket headers, HTTP/SOCKS5 proxies, socket tuning,
  versioned asynchronous session stores and opt-in Rust-native store adapters.
  Add enhanced-authentication callbacks, tracked reauthentication, optional
  SCRAM-SHA-256, redirect/SRV policies, explicit TLS backend/root/identity policies,
  ALPN, and redacted, zeroizing owned TLS and SCRAM secrets. Feature forwarding is
  explicit for both protocol dependencies; disabled capabilities fail at start.
- Native wrapper core: Add MQTT 5 close payloads with first-admitted-payload
  conflict detection, complete owned CONNACK and broker DISCONNECT details,
  authentication/redirect events, outgoing packet identifiers, and payload-free
  lifecycle/admission/completion tracing spans. Runtime and TLS construction
  failures are returned before starting a driver thread.
- Rust v5 client: Add `set_local_incoming_packet_size_limit` to configure the
  decoder independently of CONNECT Maximum Packet Size, and
  `take_connection_failure_packet` to observe rejected CONNACK and broker
  DISCONNECT properties after poll error/redirect handling. Add eager
  `SrvResolver::system()` construction and typed broker-disconnect failures for
  tracked authentication exchanges. This also added `BrokerDisconnected` to the
  exhaustive `AuthFailureReason` enum; callers with exhaustive matches written
  before that addition must handle the new variant. The enum remains exhaustive.
- Native wrapper core: Preserve protocol, connection phase/generation, and
  operation identifiers in structured errors. SRV redirects report their
  selected endpoint before connection success. JavaScript and Python decode
  the supplemental connection/authentication/redirect events as owned values.
- Rust v4/v5 clients: Ordered shutdown is now available behind the opt-in
  `ordered-shutdown` Cargo feature. Existing default builds retain the baseline
  admission and request representation; enabling the feature opts into the
  ordered fence and `DisconnectNotice` APIs. The feature is build-time isolated,
  not selectable independently per client instance in a unified dependency build.
- Rust v4/v5 clients: Add `disconnect_after_queued()` and timeout/`try_*`
  counterparts, returning a `DisconnectNotice`. The publish-only fence includes
  preceding tracked, untracked, and replayed publishes through their QoS completion
  milestones; success requires DISCONNECT transport flush and required persistence.
  MQTT 5 preserves supplied disconnect reason/properties and reports negative
  publish acknowledgements as failures. Cloned managed clients share admission
  order and reject later operations with `ClientError::Closing`.
  Total deadlines begin at successful admission, not at event-loop observation.
  Fences are process-local; notices report timeout, transport/protocol/persistence
  failure, supersession, receiver loss, and session reset/redirect explicitly.
  External senders cannot provide managed completion. Existing `disconnect()`
  still drains only protocol-admitted work; `disconnect_now()` remains immediate.
  See [ordered shutdown](docs/recipes/ordered-shutdown.md) for the policy comparison,
  concurrency contract, and timeout/persistence cleanup requirements.
- `rumqttc` for Python: Complete public-boundary validation, reconnect and
  acknowledgement coverage, panic containment, bounded child-process lifecycle
  checks, installed wheel/sdist verification across CPython 3.10–3.14, and
  transport, timeout, threading, cleanup, and MQTT 5 property documentation.
- `rumqttc` for Python: Complete cross-protocol saturation, event-overflow,
  TLS/WSS identity, graceful-timeout, acknowledgement-ownership, real MQTT
  cancellation-race, cross-thread loop-shutdown, and native-thread leak
  verification. Installed-wheel tests now run outside the checkout, Linux
  policy auditing and missing-linker source-build failures are enforced, and
  manual acknowledgements use an independent bounded admission lane whose
  capacity remains held through native completion after caller cancellation.
- `rumqttc` for Python: Add a typed CPython 3.10–3.14 `asyncio` package for
  MQTT 3.1.1 and MQTT 5. The PyO3 wrapper provides bounded admission,
  MQTT-aware completions, single-consumer events, manual acknowledgements,
  structured errors, loop affinity, and deterministic graceful, immediate,
  garbage-collection, and interpreter-exit cleanup.
- `@rumqtt-next/rumqttc`: Add the pre-stable Node-API JavaScript/TypeScript client for
  MQTT 3.1.1 and MQTT 5 with bounded async admission, tracked completions,
  single-consumer events, manual acknowledgements, structured errors, and
  deterministic shutdown across Node.js, local Deno, and Bun. Release packaging
  supplies platform-specific native artifacts for supported Linux, macOS, and
  Windows targets.
- `rumqttc-wrapper-core`: Add repeatable first-CONNACK observation, stable
  machine-readable error codes and retryability, distinct immediate-shutdown
  terminal reporting, and driver-thread panic containment for asynchronous
  native wrappers. The C wrapper now consumes the shared classification and
  exposes the fine-grained error code.
- `rumqttc-wrapper-core` / `rumqttc-c` (Breaking Change): Replace nullable MQTT
  5 command fields with explicit operation-specific protocol options and add
  MQTT 5 SUBSCRIBE properties, per-filter No Local/Retain As Published/Retain
  Handling, and UNSUBSCRIBE User Properties. Rust callers now set
  `PublishCommand::protocol`, both scopes of `SubscribeCommand`, and an
  `UnsubscribeCommand`; C callers initialize the new v5 records, select
  `RUMQTTC_PROTOCOL_OPTIONS_V5`, and pass the new subscribe/unsubscribe options
  argument. Version-neutral commands remain valid for MQTT 3.1.1 and MQTT 5,
  while every v5 variant is rejected before admission on MQTT 3.1.1.
- `rumqttc` v5: Validate SUBSCRIBE/UNSUBSCRIBE properties and reject No Local on
  shared subscriptions before request-channel admission instead of allowing an
  invalid packet to fail during event-loop serialization.
- `mqttbytes-core-next`, `mqttbytes-v4-next`, and `mqttbytes-v5-next`: Add a
  feature-free MQTT codec. Borrowed packet and property views decode from
  slices, expose validated restartable iterators, compute exact encoded
  lengths, and encode transactionally into caller-provided buffers.
  Downstream dependencies that disable default features should enable
  `alloc` for the owned packet API or `codec` for Tokio framing. Direct owned
  packet readers that take a fixed header now validate framing and packet
  fields for exactly one frame.
- MQTT 5 checks shared-filter syntax before subscribing or unsubscribing and
  retains the broker's refusal reason when a CONNACK includes authentication data.
  The standalone Will helpers apply the same field rules as CONNECT.
- MQTT 5 classifies an empty PUBLISH topic without an alias and No Local on a
  shared subscription as protocol errors. MQTT 3.1.1 CONNECT decoding exposes
  a dedicated error for an empty ClientId with CleanSession disabled, so a
  server can return CONNACK `0x02`.
- Restore fast owned PING decoding in both codecs and compact MQTT 5 publish
  acknowledgement encoding. Bounded length-prefixed field writes preserve the
  destination and cursor position on capacity errors.
- Decode and copy owned UNSUBSCRIBE filters in one pass and avoid duplicate
  filter validation during encoding in both MQTT codecs.
- Decode MQTT 3.1.1 identifier-only acknowledgements in place. Standalone
  MQTT 3.1.1 and MQTT 5 publish acknowledgement readers validate the exact
  frame and decode directly into the requested type.
- Write batched ACK reason codes directly into the output buffer. Owned MQTT 5
  packets collect properties and ACK reasons during validation, and SUBSCRIBE
  preserves the invalid Retain Handling value in its error.
- Require an Authentication Method on successful MQTT 5 CONNACKs that carry
  Authentication Data. Bound initial reason-list allocation when decoding
  MQTT 5 SUBACK and UNSUBACK packets.
- Collect owned MQTT 3.1.1 SUBACK reasons during validation. Report unknown
  MQTT 5 Property Identifiers above 255 as `InvalidPropertyIdentifier` with
  the full wire value.
- Reject PING and MQTT 3.1.1 DISCONNECT headers with a nonzero Remaining Length
  during inspection. Reject oversized owned packets before validating field
  contents. Fixed-header writes leave bounded cursors unchanged when the header
  cannot fit.
- Speed up validation of longer MQTT 5 PUBLISH topics using the existing bulk
  search for NUL and wildcard characters.
- MQTT 5 borrowed PUBLISH codecs check UTF-8 when Payload Format Indicator is
  1. The owned and Tokio codecs preserve the existing payload behavior. Clients
  can enable receive validation with `MqttOptions::set_validate_incoming_publish_payload`
  to send DISCONNECT reason `0x99` when the payload is invalid.
- Documentation: Add checked-in Docker Compose usage examples that build and
  run MQTT 3.1.1 and MQTT 5 clients against a health-checked Mosquitto broker.
- `rumqttc-core`: Add eager, fallible rustls constructors for native roots or
  PEM roots with optional PEM client authentication. Malformed or incompatible
  TLS material is now reportable before a connection or wrapper driver starts.
- `rumqttc` v5: Add `PublishAdmissionPolicy` and managed strict publish
  admission. Strict clients receive typed pending/rejection outcomes while v5
  owns coherent negotiated publish capabilities, connection-scoped Topic Alias
  mappings, and reconnect invalidation; the default policy retains offline
  queueing behavior.
- `rumqttc-wrapper-core`: Add cloneable, repeatably observable completion
  handles and a host-neutral `NativeClientCloser` for coalesced graceful close,
  immediate escalation, and bounded joining.
- `rumqttc-c`: Refine the unpublished ABI before its first release with
  unit-bearing timed function names, caller-bounded immediate close and
  fallible client destruction, explicit non-waiting abandonment, logically
  const completion inspection, independently optional accessor outputs, and
  C11/C++17 initializer macros for every extensible public record.
- `rumqttc-c`: Add a portable C11 broker-backed integration and stress suite
  covering both MQTT protocols, tracked QoS completion, incoming publishes,
  manual acknowledgements, overload, reconnect, bounded shutdown, native
  concurrency, and repeated thread-safe teardown. Add complete C examples for
  polling, multithreaded publishing, tracked completions, manual ACK, and
  graceful/immediate shutdown, and compile and run them in CI.
- `rumqttc-c`: Add the pre-stable ABI-0.1 C wrapper as independently versioned
  `rumqttc-c-next` 0.1.0-alpha, producing one
  shared/static library and checked-in C11/C++ header for MQTT 3.1.1 and MQTT 5.
  The pull-based API uses opaque owned handles, bounded nonblocking admission,
  tracked MQTT-aware completions, manual acknowledgements, structured errors,
  panic containment, and idempotent bounded shutdown.
- `rumqttc-c`: Add compiler-derived, target-specific C ABI contracts, a
  controlled compatibility mutation corpus, authenticated released-artifact
  baselines, cumulative ABI containment checks, current header/export equality,
  and ABI-line-specific shared-library identities. Historical comparisons fail
  closed on unsupported or mismatched host architectures, and prerelease CMake
  metadata cannot satisfy a request for the future stable package version.
  Generic Unix installs retain their real unversioned shared library rather
  than replacing it with a self-referential symlink. Reused ABI report
  directories cannot retain a stale no-baseline result and bypass historical
  comparison.
- `rumqttc-wrapper-core`: Publish the native-wrapper infrastructure crate on
  crates.io as `rumqttc-wrapper-core-next`, alongside the coordinated
  `rumqttc-next` release.
- `mqttbytes` v4/v5: Publish the MQTT 3.1.1 and MQTT 5 packet codecs as
  `mqttbytes-v4-next` and `mqttbytes-v5-next`. All three codec crates now
  support `no_std` targets with an allocator when default features are disabled.
- Testing: Add a sustained cgroup-v2 memory-stability acceptance profile for
  both plain-TCP clients, with deterministic QoS 1 traffic, subscription churn,
  broker restarts, objective growth/trend criteria, and preserved raw results.
- `rumqttc` v5: Add explicit bounded MQTT 5 broker redirects through
  `RedirectPolicy`, `RedirectTargetProfile`, `RedirectOutcome`, `Event::Redirect`,
  and structured `ConnectionError::Redirect` failures. CONNACK and DISCONNECT
  `Use Another Server`/`Server Moved` responses now retain their Server Reference
  and source packet, validate MQTT authority targets plus absolute `mqtt`,
  `mqtts`, `ws`, and `wss` URIs, detect normalized endpoint loops, and preserve
  the original redirect when a target connection fails. WebSocket redirect
  paths and queries are retained as the handshake request target. Fallible
  profile construction reports scheme/transport and disabled-feature failures
  without deriving credentials from the URI. Application-approved
  `_service._tcp.domain` authorities now resolve asynchronously through DNS SRV,
  follow RFC 2782 priority and weight ordering, and fail over across transport
  establishment failures. Applications can inject an `SrvResolver` for controlled
  DNS environments; the opt-in `system-srv-resolver` feature lazily uses host
  system configuration through Hickory. Queued graceful and immediate disconnects
  take precedence over following a redirect.
- `rumqttc` v5: Add `MqttStateBuilder::client_receive_maximum(u16)` and
  `MqttState::set_client_receive_maximum(Option<u16>)` for low-level clients
  enforcing the Receive Maximum they advertise in CONNECT.
- Testing: Add a Linux/x86_64 static-musl acceptance profile that continuously
  exercises both plain-TCP clients under a kernel-enforced 10 MiB process-memory
  limit, including QoS 1 traffic, keep-alive, connection loss, and reconnection.
- `rumqttc` v4/v5: Add first-party SOCKS5 proxy support, including proxy-side
  DNS resolution and RFC 1929 username/password authentication. Add independent
  `http-proxy` and `socks-proxy` features while retaining `proxy` as an umbrella
  that enables both.
- `rumqttc` v4/v5: Add Linux-only `NetworkOptions::set_mptcp(...)` for opt-in
  Multipath TCP connections, with regular TCP fallback when the local kernel
  reports MPTCP as unavailable or disabled.
### Changed
- Native wrapper core (pre-stable Rust API): `CommonConfig::broker` replaces
  host/port fields with `BrokerTarget`; MQTT 5 CONNECT options are nested under
  `V5Config::connect_properties`. `IncomingPacketLimit` replaces the scalar local
  limit. `TlsConfig` uses explicit roots and identity variants; `rustls_pem`
  migrates the original optional PEM fields with the same trust policy.
  `Connected` gains `details`, and `Outgoing` now carries `OutgoingEvent`.
  Configuration records containing callback owners are `Clone`, not `Copy`.
  Existing C/JavaScript/Python configuration inputs retain their PEM and scalar
  limit behavior through conversion; new foreign-language APIs are separate work.
- `@rumqtt-next/rumqttc`: Make `connect()` the only native startup boundary,
  add stable pre-connect rejection, protocol-aware TypeScript operation options,
  Node/Bun `Buffer` results, `Promise<void>` manual acknowledgements, and
  Node-API panic containment. Expand direct and installed-package coverage for
  Node.js, Deno, Bun, TLS, backpressure, lifecycle cleanup, and release artifacts.
- `rumqttc-wrapper-core` / `rumqttc-c` / `rumqttc-js`: Re-license as MIT OR
  Apache-2.0 with separate `native-wrappers/LICENSE-MIT` and
  `native-wrappers/LICENSE-APACHE` files.
- Repository: Move `rumqttc-wrapper-core` and `rumqttc-c` into the independent
  `native-wrappers` Cargo workspace with its own lockfile and CI, while keeping
  both crates in this repository for coordinated client and wrapper changes.
- `rumqttc-wrapper-core` (Breaking Change): Replace the bidirectional
  `V5PublishProperties` model with `V5OutgoingPublishProperties` and
  `V5IncomingPublishProperties`. Client-originated publishes can no longer
  represent Subscription Identifiers, while incoming publishes retain every
  received identifier. Native protocol types and operations are now confined
  to a private enum-dispatched backend without changing protocol selection,
  runtime ownership, admission semantics, or the one-package support contract.
  MQTT 3.1.1 wrapper notation is consistently `v4`/`V4`: wrapper-core now uses
  `V4Config`, `ProtocolConfig::V4`, `ProtocolVersion::V4`, and
  `ClientConfig::v4`; the pre-stable C API now uses `RUMQTTC_PROTOCOL_V4` and
  `rumqttc_config_set_v4_clean_session`. The C rename is an intentional source
  and ABI change, and the regenerated header was compared against the checked-in
  header.
- `rumqttc-core`: Make the fallible PEM-root rustls constructor borrow CA bytes
  instead of requiring an owned allocation.
- `rumqttc-c`: Refactor the C examples to use small, operation-focused helpers
  and straightforward early returns, removing all `goto`-based cleanup.
- `rumqttc-wrapper-core` (Breaking Change): Completion observation methods now
  borrow `CompletionHandle`; cloned blocking and async observers share one
  immutable terminal result. MQTT 5 capability-dependent publishes before
  CONNACK now report transient backpressure through v5 strict admission.
- `rumqttc-wrapper-core`: Consolidate operation/shutdown state, delegate MQTT 5
  publish capability and Topic Alias admission to `rumqttc-v5`, and use the
  shared `rumqttc-core` rustls constructors without direct rustls parsing
  dependencies.
- `rumqttc-c`: Completion polling/waiting is safely repeatable, and concurrent
  close calls use the shared wrapper-core close coordinator and one timeout
  budget without changing the C ABI.
- `mqttbytes` v4/v5 (Breaking Change): Gate the `tokio-util` framed `Codec`
  behind a new opt-in `codec` feature. The default `std` feature no longer
  activates `tokio-util`; `codec` implies `std`.
- `rumqttc` v4/v5: Improve small-packet decoding by exposing selected shared codec primitives to
  cross-crate inlining.
- Documentation: Add a v4/v5 recipe for broker-acknowledged sequential publishing
  with `publish_tracked()` and `wait_completion_async()`.
- Documentation: Explain how to assign distinct Cargo dependency names when
  one crate uses both `rumqttc-v4-next` and `rumqttc-v5-next`.
- Documentation: Expand the upstream migration guidance for WebSocket broker
  targets, `wss://` construction, broker/transport mismatch errors, and
  explicit TLS backend selection in dual-backend dependency graphs.
- `rumqttc` v4/v5: Consolidate the optional file-backed session adapters into
  `rumqttc-session-store-file-next`, with independent `v4` and `v5` features.
- `rumqttc` v4/v5 (Breaking Change): Replace public-field `Proxy`, `ProxyType`,
  and `ProxyAuth` configuration with `Proxy::http(...)`, `Proxy::https(...)`,
  `Proxy::socks5(...)`, and `.with_credentials(...)`; proxy debug output now
  redacts passwords.
- `rumqttc` v4/v5: Remove the redundant flush-only checkpoint while keeping the uninterrupted
  first wire QoS 1/2 PUBLISH at `DUP=0` and storing/restoring its recovery representation with
  `DUP=1`. This reduces save count and submitted checkpoint bytes. A crash after the admission
  checkpoint but before transport submission can make the broker's first observed copy carry
  `DUP=1`; this is a documented conservative recovery trade-off, and strict conformance is not
  claimed for that exact first-transmission edge case.
### Deprecated
### Removed
- `rumqttc` v4/v5 (Breaking Change): Remove the obsolete outgoing publish flush-attempt
  diagnostic field and the v5 `MqttState::mark_outgoing_publishes_flush_attempted()` method;
  reconnect cleanup now always prepares admitted QoS 1/2 publishes as retransmissions.
### Fixed
- `rumqttc` for Python: Reject MQTT 5 text-marked publishes whose payload is
  not well-formed UTF-8 and reject No Local on shared subscriptions at the
  Python boundary, before native command admission.
- `rumqttc` for Python: Allow MQTT 5 publishes with a zero-length Topic Name to
  reach native admission when they include a Topic Alias, so an existing
  connection-scoped alias mapping can be reused as permitted by the protocol.
- `rumqttc` for Python: Bound the production Tokio adapter to two measured
  blocking workers, preventing completion bursts and concurrent client churn
  from retaining Tokio's default allowance of hundreds of threads. Reserve one
  worker for Python result delivery and apply each shutdown timeout to both
  admission and execution, so a short close cannot wait behind an unrelated
  long-running native operation beyond its own deadline. Dispatch immediate
  shutdown before waiting for a blocking join slot, ensuring a timed-out
  `close_now()` still terminates the native driver and connection. Escalate a
  graceful-close failure to that same nonblocking signal so a client committed
  to closing cannot retain a live driver when blocking-slot admission expires.
  Arm the same escalation as a cancellation guard before waiting for admission,
  preventing a canceled graceful-close future from stranding its connection.
- `@rumqtt-next/rumqttc`: Keep a returned event iterator reserved until all of its
  pending reads settle, and discard manual-acknowledgement handles whenever the
  native connection generation changes or the driver terminates. Give every
  graceful-close caller an independent timeout observation, keep the event stream
  drainable during and after graceful shutdown until its terminal event is consumed,
  and omit absent event properties and MQTT 3.1.1 unsubscribe results to match the
  TypeScript optional-field contract.
- `rumqttc-wrapper-core`: Yield the single-threaded driver runtime after synchronous wrapper-control
  work so sustained diagnostics or completion traffic cannot starve MQTT socket progress.
- `rumqttc` v5: Wake strict publish admission futures when their event loop is dropped or reaches
  terminal `RequestsDone`, returning the original request as disconnected, and prevent bounded-
  channel progress notifications from being missed between an admission attempt and its capacity
  wait or delayed until the event loop receives unrelated network activity.
- `rumqttc` v5: Preserve blocking request-channel backpressure for synchronous publishes using
  strict negotiated-capability admission.
- `rumqttc` v5: Keep strict publish admission's Topic Alias mappings synchronized with automatic
  `Monotonic` and `Lru` assignments so valid later alias-only publishes are admitted.
- `rumqttc-wrapper-core`: Preserve a completed graceful-close result when a later idempotent
  immediate-close request has no shutdown work left to escalate.
- `rumqttc-wrapper-core`: Bound concurrent graceful and immediate close-state coordination by each
  caller's supplied shutdown timeout.
- `rumqttc-c`: Preserve operation timeout failures as cached terminal completion results; report
  pending completion access as `WOULD_BLOCK`; and distinguish local `INVALID_STATE`, internal,
  and genuine `SHUTDOWN` failures in structured error classifications.
- `rumqttc-c`: Install the Windows DLL import library and propagate `RUMQTTC_STATIC` from CMake's
  imported static target so packaged Windows shared and static consumers link without manual fixes.
- `rumqttc-c`: Make installed pkg-config metadata relocatable and report the correct private
  static-link dependencies on Linux, macOS, and Windows.
- `rumqttc-c`: Retry driver-thread joining after a completed graceful close times out during
  cleanup, and preserve MQTT 5 `NoSubscriptionExisted` (`0x11`) unsubscribe results in the C API.
- `rumqttc-c`: Mark raw-pointer Rust ABI exports as unsafe, propagate static system dependencies
  from CMake targets, and release timeout errors in the documented polling loop.
- `rumqttc-c`: Expose explicit `rumqttc::rumqttc_shared` and `rumqttc::rumqttc_static` CMake package
  targets while retaining `rumqttc::rumqttc` as the static-compatible default.
- `rumqttc-c`: Make byte/string copy helpers safe for overlapping buffers and document error kind
  `0` as `RUMQTTC_ERROR_NONE` for local status-only failures.
- `rumqttc-c`: Bound concurrent graceful-close coordination within each caller's timeout and ignore
  absent MQTT 5 payload-format values instead of validating inactive storage.
- `rumqttc` v4/v5 / `rumqttc-wrapper-core`: Reject publish Topic Names containing U+0000 or
  exceeding MQTT's 65,535-byte UTF-8 string limit before request admission, preventing malformed
  publications from reaching serialization or reconnect replay.
- `rumqttc-wrapper-core`: Keep immediate shutdown observable after its one-shot wake-up is consumed,
  preventing later event deliveries from turning shutdown into an event-buffer timeout. Treat MQTT
  5 publish capabilities as unknown before CONNACK and during reconnect, so capability-dependent
  nonblocking admission reports transient backpressure and asynchronous admission resumes after
  negotiation instead of admitting work against permissive defaults.
- `rumqttc-wrapper-core`: Validate MQTT 5 publishes against the broker's negotiated Maximum QoS and
  Retain Available capabilities before admission and Topic Alias mutation, preventing a locally
  rejected binding from authorizing a later alias-only publish.
- `rumqttc-wrapper-core`: Complete diagnostics admitted before a graceful-disconnect barrier with
  the final cached driver snapshot instead of abandoning their handles during shutdown.
- `rumqttc-wrapper-core`: Accept password-only CONNECT authentication for MQTT 5 while retaining
  MQTT 3.1.1's username dependency. Reject client identifiers and usernames containing U+0000 or
  exceeding the MQTT two-byte UTF-8 length, and reject oversized binary passwords, before starting
  the background driver.
- `rumqttc` v5 / `rumqttc-wrapper-core` (Breaking Change): Preserve whether an active QoS 2
  `PUBREL` was replayed during recovery until its `PUBCOMP` arrives. Recovery reason
  `PacketIdentifierNotFound` (`0x92`) now produces the explicit successful
  `PublishResult::Qos2Recovered` outcome and wrapper `Qos2Completed` completion, while the same
  reason outside recovery remains a broker rejection. Client-originated wrapper publishes also
  reject an empty Topic Name without a nonzero Topic Alias in the wrapper validation layer.
- `rumqttc-wrapper-core`: Wake capacity-waiting synchronous and asynchronous admissions when the
  driver reaches a terminal lifecycle state, so terminal failures cannot leave admissions blocked
  after the MQTT request receiver has closed.
- `rumqttc` v5 / `rumqttc-wrapper-core` (Breaking Change): Make the producer-synchronized
  reconnect-boundary repair for Topic Alias publishes retain its seed at the exact cleanup drain
  boundary and apply later rebindings in admission order. This prevents an earlier alias-only
  publish from being resolved through a later rebinding. The repair method no longer accepts a
  caller snapshot; recoverable publishes are rewritten with a concrete Topic Name and no
  connection-scoped alias, while unrecoverable tracked publishes fail locally with
  `TopicAliasReplayUnavailable` instead of entering the replacement connection.
- `rumqttc` v4/v5: Add an event-loop reconnect-boundary drain for connection-scoped manual
  `PUBACK`/`PUBREC` requests admitted concurrently with connection-loss cleanup. Native owners can
  synchronize this drain with their acknowledgement-token generation so a late acknowledgement
  cannot enter the replacement connection; unrelated queued requests retain their order and
  replay behavior.
- `rumqttc` v4: Treat the configured in-flight value exclusively as the local
  outgoing QoS 1/2 PUBLISH count. Packet identifiers now use the full MQTT
  non-zero 16-bit range, control traffic remains schedulable when the publish
  window is full, QoS 2 retains its slot through PUBCOMP, and reconnect replay
  reconstructs connection-local occupancy. The v4 persisted-session format is
  bumped to version 2 and no longer stores allocator or acknowledgement-frontier
  counters; version 1 canonical checkpoints are rejected. The obsolete v4
  `OutboundDiagnostics::outgoing_puback_waiting` field is removed with that
  acknowledgement-frontier implementation.
- `rumqttc` v5: Decouple the unified non-zero 16-bit packet-identifier namespace
  from both the configured outgoing upper limit and the broker's Receive
  Maximum. Those values now limit only outgoing QoS 1/2 PUBLISH send quota;
  successful QoS 2 retains quota through PUBCOMP, rejected PUBREC releases it,
  and restored PUBREL consumes no new-connection quota. The v5 persisted-session
  model and codec are bumped to version 2, remove allocator and acknowledgement-
  frontier fields, and explicitly reject version 1 canonical checkpoints. The
  obsolete v5 `OutboundDiagnostics::outgoing_puback_waiting` field is removed.
- `rumqttc` v5: Validate duplicate and malformed CONNACK Maximum QoS, Retain Available,
  Wildcard Subscription Available, Subscription Identifier Available, and Shared Subscription
  Available properties, and enforce every advertised restriction for fresh, queued, and replayed
  PUBLISH/SUBSCRIBE requests. Unsupported tracked requests now complete locally through
  `PublishNoticeError::QoSNotSupported`, `PublishNoticeError::RetainNotSupported`, or the
  corresponding capability-specific `SubscribeNoticeError` without closing the valid connection;
  omitted properties restore their permissive MQTT defaults on reconnect.
- `rumqttc` v5: Scope negotiated Receive Maximum, Maximum Packet Size,
  Retain Available, and Topic Alias Maximum values to one network connection. Restore configured
  defaults when CONNACK omits them, enforce the client-advertised Receive Maximum for incoming
  QoS 1/2 publishes with `DISCONNECT(ReceiveMaximumExceeded)` on overflow, enforce the broker's
  limit in the public low-level state transition (including publishes sent before CONNACK), and
  keep non-PUBLISH control packets progressing when the outgoing publish quota is exhausted.
- `rumqttc` v4/v5: Reject malformed public codec packet states before
  serialization, including empty subscribe/unsubscribe and acknowledgement
  payloads, zero SUBACK/UNSUBACK packet identifiers, and failed CONNACK packets
  with Session Present set.
- `rumqttc` v4/v5: Preserve existing output-buffer contents when appending a
  CONNECT packet, so its final flags byte is updated at the correct absolute
  position.
- `mqttbytes-core` and `rumqttc` v4/v5: Remove avoidable library panic paths
  from fixed-header/filter helpers, WebSocket subprotocol setup, and TLS backend
  dispatch; invalid TLS backend combinations now return
  `UnsupportedBackendConfiguration`.
### Security
- `rumqttc` v5 redirects are disabled by default. Isolated redirect profiles
  clear CONNECT/enhanced authentication, proxy and websocket credential hooks,
  Client Identifier, and session/checkpoint reuse unless the application
  explicitly opts each boundary back in. TLS identity is derived from the
  redirected hostname, and old endpoint checkpoints are not loaded or deleted
  by an isolated target.

---

## [rumqttc-next 0.35.0] - 19-12-2026

### Added

- Both synchronous clients now provide `Client::publish_tracked()` and
  `Client::try_publish_tracked()` for monitoring publish completion. (#16)

### Changed

- **Breaking change for synchronous clients.** Use `Connection::eventloop()`
  and `eventloop_mut()` in place of the public `eventloop` field. See the
  [migration guide](https://github.com/thehouseisonfire/rumqtt/blob/rumqttc-next-0.35.0/MIGRATION.md#synchronous-receive) for a `recv_timeout()`
  example and guidance on accessing the event loop.
- Update the WebSocket and MQTT 5 SCRAM dependencies and the logger used by
  examples. Refresh the workspace lockfile and update the Rustls examples to
  use the fallible platform-root configuration helper.
- Lower the minimum supported Rust version to 1.88.

### Fixed

- `Connection::try_recv()` drives I/O and timers and preserves pending work
  across synchronous receive calls. (#15)
- Both clients send keep-alive probes during publish and subscription traffic.
  MQTT 5 applies the broker's Server Keep Alive override to the current
  connection. (#14)

---

## [rumqttc-next 0.34.0-alpha] - 19-07-2026


### Added
- `rumqttc` v4/v5: Add opt-in `tracing` lifecycle events for connection attempts,
  establishment and loss, session restoration, replay preparation, and typed
  protocol violations. Add a separate `tracing-log-compat` feature for textual
  fallback through `log` when no tracing subscriber is active.
- `rumqttc` v4/v5: Add an opt-in `stream` feature with `EventLoop::into_stream()` for driving async event loops through `futures_core::Stream`.
- `rumqttc` v4/v5: Add structured runtime diagnostics via `EventLoop::diagnostics()` and
  `MqttState::outbound_diagnostics()` for observing connection, queue, session, batching, and outbound protocol state.
- `rumqttc` v4/v5: Add fallible TLS defaults, MQTT option validation, fallible option/client builders, and v4 fallible setters for configuration paths that can fail before connecting.
- `rumqttc` v4/v5: Add `ValidatedTopicFilter`, `TopicFilter`, and `SubscribeFilterInput` for reusable validated MQTT topic filters in subscribe and unsubscribe APIs, plus high-level multi-unsubscribe methods.
- `rumqttc` v4: Add `is_mqtt_minimum_client_id(...)`, an advisory helper for checking whether a ClientId fits the MQTT 3.1.1 1-23 byte ASCII alphanumeric profile that every compliant server must accept.
- `rumqttc` v4: Add opt-in client-side persistent session storage via `SessionStore`, `SessionStoreKey`,
  `PersistedSession`, `PersistedSession::encode`/`decode`, `MqttOptions::set_session_store(...)`,
  `MqttOptions::set_session_store_scope(...)`, and builder `.session_store(...)`. When configured with
  `clean_session(false)`, the event loop can restore local QoS/session state across newly constructed clients or
  process restarts, including in-flight publishes, `PUBREL`, `SUBSCRIBE`, and `UNSUBSCRIBE` requests. This is a
  storage API and backend-neutral checkpoint model; applications provide durable storage layout, and rumqttc does
  not include a built-in file store. `SessionStore` persists MQTT protocol recovery state, not a durable application
  outbox for every submitted request. Exactly one active event loop may own a session-store key at a time.
- `rumqttc` v5: Add `MqttStateBuilder::client_topic_alias_max(u16)` builder method and `MqttState::set_client_topic_alias_max(Option<u16>)` to configure the incoming Topic Alias Maximum, propagated from `MqttOptions::topic_alias_max()` at connect time.
- `rumqttc` v5: Add opt-in client-side persistent session storage via `SessionStore`, `SessionStoreKey`,
  `PersistedSession`, `PersistedSession::encode`/`decode`, `MqttOptions::set_session_store(...)`,
  `MqttOptions::set_session_store_scope(...)`, and builder `.session_store(...)`. When configured with
  `clean_start(false)`, the event loop can restore local QoS/session state across newly constructed clients or
  process restarts, including in-flight publishes, `PUBREL`, `SUBSCRIBE`, and `UNSUBSCRIBE` requests. This is a
  storage API and backend-neutral checkpoint model; applications provide durable storage layout, and rumqttc does
  not include a built-in file store. `SessionStore` persists MQTT protocol recovery state, not a durable application
  outbox for every submitted request. Exactly one active event loop may own a session-store key at a time.
### Changed
- `rumqttc` v4/v5: Clarify that graceful disconnect uses the control-request lane,
  drains protocol-admitted work rather than every channel-accepted request, and
  that `disconnect_now()` is priority-scheduled rather than preemptive.
- `rumqttc-core` (Breaking Change): Change `validate_response_headers(...)` to borrow its WebSocket response instead of consuming it.
- `rumqttc` v5 (Breaking Change): Flatten redundant `mqttbytes::v5` module nesting. `PacketType`, `FixedHeader`, `Error`, `check()`, `qos()`, and codec helper functions now live at `mqttbytes::` instead of `mqttbytes::v5::`, matching the v4 crate's layout. `mqttbytes::v5::` still exists and re-exports packet-level types (`Packet`, `Connect`, `Publish`, etc.).
- `rumqttc` v4/v5 (Breaking Change): Normalize `PingReq`/`PingResp` enum variants to unit variants in both `Packet` and `Request` enums across both crates. `Packet::PingReq`, `Packet::PingResp`, `Request::PingReq`, and `Request::PingResp` are now unit variants consistently in v4 and v5. The `PingReq` and `PingResp` structs are preserved for codec use.
- `rumqttc` v5 (Breaking Change): Rename `Filter` to `SubscribeFilter` for parity with the v4 crate.
- `rumqttc` v4/v5 (Breaking Change): Unify publish API with `PublishOptions` and `IntoPublishPayload`. Replace scattered publish method variants (`publish`, `publish_bytes`, `publish_with_properties`, `publish_bytes_with_properties` and their tracked/`try_` counterparts) with a single set of publish methods that accept a `PublishOptions` struct and a generic payload implementing `IntoPublishPayload`. `PublishOptions` is a builder-style struct that bundles QoS, retain flag, and optional `PublishProperties`; use `.retained()` for the constant retained case or `.retain(bool)` for dynamic retain policies. `IntoPublishPayload` allows callers to pass `&str`, `&[u8]`, `[u8; N]`, `Bytes`, `Vec<u8>`, and `String` directly.
- `rumqttc` v4 (Breaking Change): Make `EventLoop::network` private for v5 parity, and so downstream code can no longer access the live transport and inject arbitrary MQTT packets, including a second `CONNECT`, on an existing connection.
- `rumqttc` v4 (Breaking Change): Remove the public `Protocol` enum and `Connect::protocol` field. The v4 CONNECT codec now always emits MQTT protocol level `0x04` and rejects other protocol levels on decode.
- `rumqttc` v4 (Breaking Change): Add state-level `ProtocolViolation`, remove `StateError::WrongPacket`, and report duplicate or post-handshake invalid inbound packets as protocol-state errors instead of codec format errors.
- `rumqttc` v5 (Breaking Change): Add state-level `ProtocolViolation`, remove `StateError::WrongPacket`, report duplicate or post-handshake invalid inbound packets as protocol-state errors, and avoid queueing rejected inbound packets as successful events.
- `mqttbytes-core` (Breaking Change): Change `write_mqtt_bytes(...)` and `write_mqtt_string(...)` to return `Result<(), Error>` so oversized MQTT two-byte length-prefixed fields report `Error::PayloadTooLong` instead of panicking.
- `rumqttc` v5 (Breaking Change): Validate incoming topic aliases against the client's advertised Topic Alias Maximum per [MQTT-3.1.2-26]/[MQTT-3.1.2-27]. Servers sending aliases exceeding the limit (or any alias when the maximum is 0/absent) now trigger a `DISCONNECT(TopicAliasInvalid)` and close the connection. Previously, any incoming alias was accepted without validation.
- `rumqttc` v4/v5 (Breaking Change): Replace boolean manual acknowledgement configuration with `AckMode::{Automatic, Manual}` via `MqttOptions::set_ack_mode(...)`, `MqttOptions::ack_mode()`, and builder `.ack_mode(...)`.
- `rumqttc` v5 (Breaking Change): Replace broker-only session resume and automatic topic-alias booleans with explicit policies: `BrokerSessionResumePolicy::{Strict, AllowBrokerOnly}` and `TopicAliasPolicy::{Disabled, Monotonic, Lru}`.
- `rumqttc` v4/v5 (Breaking Change): Replace generic `ClientError::Request` and
  `ClientError::TryRequest` with `RequestChannelFull`, `RequestChannelDisconnected`, and
  `InvalidRequest` so callers can distinguish backpressure, closed event loops, and locally rejected
  MQTT requests while still recovering the original request.
- `rumqttc` v4/v5: Clarify that `AsyncClient::from_senders(...)` and `Client::from_sender(...)`
  create low-level Flume request-sink clients without tracked operations, priority routing, or
  automatic event-loop and protocol behavior.
### Deprecated
### Removed
- `rumqttc` v4/v5 (Breaking Change): Remove public conversions from
  `flume::SendError<Request>` and `flume::TrySendError<Request>` to `ClientError`. Client request-channel failures
  continue to be reported through crate-owned `ClientError` variants.
### Fixed
- `rumqttc` v5: Record a graceful client DISCONNECT Session Expiry Interval override in the persisted
  checkpoint, preserve it across transient post-flush store failures, and clear stale checkpoints after
  abrupt connection loss or graceful-disconnect timeout when the effective expiry is zero. Nonzero-expiry
  disconnect timeouts preserve complete replay state before replacing the durable checkpoint.
- `rumqttc` v5: Keep the application-configured CONNECT Session Expiry Interval as the reconnect baseline
  after a broker CONNACK override while tracking the broker value separately for current-session persistence.
- `rumqttc` v4/v5: Return a TLS error from fallible rustls default configuration helpers when no `CryptoProvider` is available, instead of panicking in `ClientConfig::builder()`.
- `rumqttc` v5: Complete tracked publish/subscribe/unsubscribe notices only after updated persistent session state is saved. If the configured `SessionStore` fails at this durability barrier, notices now report `SessionPersistence(...)` errors instead of success.
- `rumqttc` v4/v5: Include the underlying WebSocket response validation reason in
  `ConnectionError::ResponseValidation` display output.
- `rumqttc` v5: Enforce CONNACK `Retain Available = 0` per MQTT-3.2.2-14 by rejecting retained outbound publishes, including reconnect replays, without dropping the active connection; tracked publishes report `PublishNoticeError::RetainNotSupported`.
- `rumqttc` v4/v5: Fix graceful disconnect after subscribe/unsubscribe packet-id gaps so completed publishes do not leave stale outbound drain tracking and prevent MQTT `DISCONNECT`.
- `rumqttc` v4/v5: Reset retained local session state before reconnecting with a changed ClientId so pending state from one MQTT identity is not reused under another.
- `rumqttc` v4/v5 codecs: Return `PayloadTooLong` instead of panicking when encoding MQTT strings or binary fields that exceed the MQTT two-byte length prefix limit.
- `rumqttc` v4/v5 codecs: Preserve the caller's existing output-buffer contents and length when any packet or public nested-property serialization fails, including for fields exceeding MQTT length limits.
- `rumqttc` v4/v5 codecs: Enforce MQTT UTF-8 string validation on read/write paths, rejecting malformed UTF-8 and U+0000 in MQTT strings, including publish topics, will topics, subscribe filters, and unsubscribe filters.
- `rumqttc` v4/v5: Prevent packet identifier reuse across publish, `PUBREL`, subscribe, and unsubscribe flows, returning state errors instead of silently colliding identifiers.
- `rumqttc` v4/v5: Reject zero packet identifiers and unsolicited ACK/`PUBREL` packets in codec/state handling, including tracked `SUBACK`/`UNSUBACK` and manual `PUBACK`/`PUBREC` acknowledgement flows.
- `rumqttc` v4: Reset the keepalive timeout after inbound traffic that produces response writes, QoS 0 flushes, and graceful disconnect draining, preventing premature keepalive-triggered disconnects on otherwise active connections.
- `rumqttc` v5: Reset the keepalive timeout after outbound request flushes and automatic protocol responses, preventing unnecessary `PINGREQ`s while other MQTT Control Packets keep the connection active.
- `rumqttc` v5 codecs: Reject `RequestResponseInformation` and `RequestProblemInformation` CONNECT property values > 1 and duplicate instances per [MQTT-3.1.2-28]/[MQTT-3.1.2-29], returning `Error::ProtocolError` instead of silently accepting or encoding spec-invalid values.
- `rumqttc` v5: Reject CONNACK `Response Information` when `Request Response Information` is 0 or absent per [MQTT-3.1.2-28], sending `DISCONNECT(ProtocolError)` instead of silently accepting the spec-violating server response.
- `rumqttc` v4: Panic in `MqttOptions::set_client_id(...)` when `client_id` is empty and `clean_session` is false (MQTT-3.1.3-7), closing the gap left by the 0.24.0 `set_clean_session` panic that only covered the reverse call order.
- `rumqttc` v4: Return `Error::IncorrectPacketFormat` from `Connect::write(...)` when `client_id` is empty and `clean_session` is false (MQTT-3.1.3-7), instead of silently encoding a spec-invalid CONNECT packet.
- `rumqttc` v5: Handle the CONNACK `AssignedClientIdentifier` property per MQTT-3.2.2-10. When the client sent an empty ClientId, adopt the server-assigned value into `MqttOptions::client_id` and reuse it on reconnect; reject successful CONNACK that omits or sends an empty assignment after an empty ClientId; reject the property when the client sent an explicit ClientId. Violations send `DISCONNECT(ProtocolError)` and return an error.
- `rumqttc` v5: Reject duplicate `AssignedClientIdentifier` CONNACK properties as `ProtocolError` (MQTT-3.2.2-10), instead of silently overwriting the first value.
- `rumqttc` v5: Reject outgoing `PublishProperties` with topic alias 0, returning `Error::ProtocolViolation(TopicAliasInvalid)` instead of silently encoding an invalid alias.
- `rumqttc` v5: Fix `check()` to compare total packet size (including fixed header) against `max_packet_size` instead of only the remaining length, matching the MQTT v5 spec definition of Maximum Packet Size.
- `rumqttc` v5: Fix DISCONNECT encoding for non-normal reason codes without properties to include an explicit zero Property Length byte, instead of omitting it. Only `NormalDisconnection` without properties may use the compact 2-byte form per the MQTT v5 spec.

### Security

---

## [rumqttc-next 0.33.2] - 23-05-2026


### Added
### Changed
### Deprecated
### Removed
### Fixed
- `rumqttc` v4/v5: Fix graceful disconnect drain handling so queued but unsent flow-controlled publishes do not prevent MQTT `DISCONNECT` after actual outbound protocol state has completed.
### Security

---

## [rumqttc-next 0.33.1] - 16-05-2026


### Added
### Changed
### Deprecated
### Removed
### Fixed
- `rumqttc` v4/v5: Fix Issue #6 - `disconnect_with_properties_timeout()` times out although all visible outbound QoS state is completed
### Security

---

## [rumqttc-next 0.33.0] - 03-05-2026


### Added
### Changed
- `rumqttc` v4/v5: Replace broad request-channel blocking under publish flow-control pressure with protocol-aware outbound scheduling. QoS 1/ QoS 2 publishes preserve publish ordering and wait for inflight quota plus packet-id availability, QoS 0 publishes do not bypass earlier blocked publishes, and non-`PUBLISH` control packets may pass blocked QoS 1/ QoS 2 publishes when protocol-valid.
- `rumqttc` v4/v5: Move `disconnect_now()` / `try_disconnect_now()` to a dedicated immediate shutdown channel so immediate disconnect is not blocked behind queued application work or a full application request channel.
### Deprecated
### Removed
### Fixed
- `rumqttc` v4/v5: Avoid entering packet-id collision timeout for unsent publishes. Queued publishes now wait until the next candidate packet id is free, while keepalive and eligible control traffic can continue.
### Security

---

## [rumqttc-next 0.32.0] - 03-05-2026


### Added
- `rumqttc` v5: Add opt-in automatic client-side topic alias management via `MqttOptions::set_auto_topic_aliases(...)` / builder `.auto_topic_aliases(...)`, assigning broker-supported aliases immediately before publish while preserving reconnect and replay safety.
- `rumqttc` v5: Add `TopicAliasPolicy::Lru` for opt-in automatic topic alias recycling once broker-supported aliases are exhausted.
- `rumqttc` v5: Add first-class MQTT 5 enhanced-authentication lifecycle events and tracked re-authentication notices. `Event::Auth(AuthEvent)` reports authentication start/continue/success/failure, and `reauth_tracked` / `try_reauth_tracked` return `AuthNotice` handles that resolve to structured `AuthOutcome` / `AuthNoticeError` results.
- `rumqttc` v5: Add the context-aware `Authenticator` API for enhanced authentication callbacks, including exchange kind (`InitialConnect` vs `Reauthentication`) and explicit success/failure notifications.
- `rumqttc` v5: Add `MqttState::set_authentication_method()` for low-level MQTT 5 enhanced-authentication users that process AUTH packets through `MqttState` directly.
- `rumqttc` v4/v5: Add `MqttStateBuilder` for fluent low-level `MqttState` construction via `MqttState::builder(max_inflight).manual_acks(...).build()` (v5 also exposes `.authentication_method(...)` and `.auth_manager(...)`).
### Changed
- `rumqttc` v5 (Breaking Change): Replace the packet-shaped `AuthManager` abstraction with `Authenticator`, which receives authentication context, can start initial and re-auth exchanges, and is notified when an exchange succeeds, fails, or is aborted.
- `rumqttc` v5: Manage enhanced authentication as an explicit client-side lifecycle. The client now tracks initial CONNECT authentication separately from post-CONNACK re-authentication, prevents overlapping re-auth attempts, correlates `AUTH Success` with the active exchange, and resolves active re-auth notices on disconnect, session reset, connection failure, or protocol/authentication failure.
- `rumqttc` v4/v5 (Breaking Change): Change `disconnect()`/`try_disconnect()` into graceful barriers that flush previously accepted QoS 0 publishes and drain previously accepted QoS 1/ QoS 2 publish plus tracked subscribe/unsubscribe state (`SUBACK`/`UNSUBACK`) before sending terminal DISCONNECT. Use `disconnect_now()`/`try_disconnect_now()` to preserve immediate DISCONNECT behavior, or `disconnect_with_timeout()`/`try_disconnect_with_timeout()` to bound graceful draining; if the timeout expires first, polling returns `ConnectionError::DisconnectTimeout` and DISCONNECT is not sent.
- `rumqttc` v4/v5 (Breaking Change): Split the client builder API into `ClientBuilder` and `AsyncClientBuilder`. `AsyncClient::builder(...)` now returns `AsyncClientBuilder` and uses `.build()` to produce `(AsyncClient, EventLoop)`.
### Deprecated
### Removed
- `rumqttc` v5 (Breaking Change): Remove the public `AuthManager` API in favor of `Authenticator`.
- `rumqttc` v4/v5 (Breaking Change): Remove `AsyncClientBuilder::build_async()` in favor of `AsyncClientBuilder::build()`.
- `rumqttc` v4/v5 (Breaking Change): Remove public `MqttState::new()` / `MqttState::new_with_auth_method()` constructors in favor of `MqttState::builder(max_inflight)`.
### Fixed
- `rumqttc` v5: Accept zero-length MQTT v5 DISCONNECT packets in the packet reader.
- `rumqttc` v5: Validate CONNACK `Authentication Method` against the CONNECT `Authentication Method` (MQTT 5 §3.2.2.3.5); send `ProtocolError` DISCONNECT on mismatch or unexpected presence.
- `rumqttc` v5: Validate incoming AUTH `Authentication Method` against the CONNECT method; reject server-sent `ReAuthenticate` as `ProtocolError` (§3.15.2.1); normalize outgoing AUTH method (auto-fill from CONNECT, reject mismatch), and reject unsolicited or methodless `AUTH Success` packets.
- `rumqttc` v5: Avoid panics and invalid client output for AUTH packets without properties. Client-initiated re-authentication now synthesizes the configured CONNECT `Authentication Method` when possible and fails locally when no CONNECT method is available.
### Security

---

## [rumqttc-next 0.31.0] - 30-04-2026

### Added
- `rumqttc` v4/v5: Add `ClientBuilder` via `Client::builder(...)` and `AsyncClient::builder(...)`, with bounded default capacity from `MqttOptions::request_channel_capacity()`, `.capacity(n)` overrides, and explicit `.unbounded()` request-channel opt-in.
- `rumqttc` v4/v5: Add ACK-returning tracked notices. `publish_tracked` resolves to a crate-local `PublishResult`, `subscribe_tracked` resolves to `SubAck`, and `unsubscribe_tracked` resolves to `UnsubAck`. ACK packets are cloned into notices while remaining visible through `Event::Incoming(...)`.
- `rumqttc` v4/v5: Add operation-specific `SubscribeNotice` and `UnsubscribeNotice` types plus `wait_completion()` / `wait_completion_async()` helpers for callers that only need completion-style behavior.
### Changed
- `rumqttc` v4/v5 (Breaking Change): Change `PublishNotice::wait()` / `wait_async()` to return detailed publish protocol results instead of `Result<(), PublishNoticeError>`. Broker ACK packets with failure/rejection reason codes are returned as protocol results; notice errors are reserved for local lifecycle failures.
- `rumqttc` v4/v5 (Breaking Change): Change tracked subscribe/unsubscribe APIs to return operation-specific detailed notices instead of the broad completion-only `RequestNotice`.
### Deprecated
### Removed
- `rumqttc` v4/v5 (Breaking Change): Remove `Client::new(options, cap)` and `AsyncClient::new(options, cap)` in favor of the builder API.
- `rumqttc` v4/v5 (Breaking Change): Remove the public `RequestNotice` / `RequestNoticeError` API in favor of `SubscribeNotice` / `SubscribeNoticeError` and `UnsubscribeNotice` / `UnsubscribeNoticeError`.
### Fixed
### Security

---

## [rumqttc-next 0.30.1] - 30-04-2026

### Added
- `rumqttc` v5: `PublishNoticeError::TopicAliasReplayUnavailable(alias)` for unreplayable alias-only publishes after reconnect.
### Changed
### Deprecated
### Removed
### Fixed
- `rumqttc` v5: Scope topic-alias mappings to the network connection lifetime (MQTT 5 §3.3.2.3.4). Split `topic_alises` into `incoming_topic_aliases`/`outgoing_topic_aliases`, clear both on CONNACK/clean/reset. Drop unreplayable alias-only publishes with `TopicAliasReplayUnavailable` instead of sending empty topics. DISCONNECT with `ProtocolError` on unknown incoming aliases. This change roughly maps to upstream [PR #1040](https://github.com/bytebeamio/rumqtt/pull/1040).
- `rumqttc` v4/v5 eventloops: Reuse a persistent never-firing placeholder sleep when keepalive is disabled, avoiding per-iteration zero-duration timer setup inside `select!`.
- `rumqttc` v5 codecs/network read path: Enforce MQTT 5 forbidden-zero property values for SUBSCRIBE `Subscription Identifier` (§3.8.2.1.2), PUBLISH `Topic Alias` (§3.3.2.3.4), and CONNECT/CONNACK `Receive Maximum` (§3.1.2.11.3, §3.2.2.3.3); preserve protocol-violation reason codes so read-side DISCONNECT uses the precise MQTT 5 reason. This change roughly maps to upstream [PR #1038](https://github.com/bytebeamio/rumqtt/pull/1038).
### Security

---

## [rumqttc-next 0.30.0] - 16-04-2026

### Added
- `rumqttc` v4/v5: Add `NetworkOptions::set_bind_addr(SocketAddr)` to bind outgoing TCP sockets to a specific local address before connect.
- `rumqttc` v4/v5: Add `TlsConfiguration::simple_native(...)` for native-tls client configuration, including secure websocket transports.
- `rumqttc` v4/v5: Add `MqttOptions::websocket_with_tls_config(...)` and `MqttOptions::try_websocket_with_default_tls(...)` so secure websocket clients can be created directly from `wss://` endpoints.
### Changed
- `rumqttc`: Bump workspace MSRV from Rust `1.85` to `1.89` and inherit `rust-version` from the workspace manifest so member crates stay aligned.
### Deprecated
### Removed
### Fixed
- `rumqttc` v4/v5: Add `SessionStateMismatch` error and `reconcile_connack_session()` validation to reject broker replies where `session_present` contradicts the client's `clean_session`/`clean_start` setting.
- `rumqttc` v4/v5: Default multi-address TCP dialing now starts resolved connection attempts with a small stagger, so a stalled first route no longer prevents later resolved addresses from being tried within the outer connect timeout.
- `rumqttc` v4/v5: Clarify that `NetworkOptions::set_bind_addr(...:fixed_port)` trades away same-family staggered fallback. With a fixed local port, the default dialer keeps one active candidate at a time until it completes or the overall connect timeout expires.
- `rumqttc` v4/v5: Secure websocket transport now defaults an implicit websocket URL port to `443` when `Transport::Wss(...)` is selected, while preserving explicit ports.
- `rumqttc` v5: Classify inbound malformed/protocol-invalid decode failures more precisely and attempt the corresponding MQTT 5 `DISCONNECT` reason code (`0x81`, `0x82`, `0x95`) before terminating. The outbound `DISCONNECT` is best-effort under write-side backpressure so protocol-error handling does not hang waiting for a non-reading peer.
### Security
- `rumqttc` v5 `auth-scram`: switch SCRAM backend dependency from `scram-2` to the maintained `scram-rs` crate.
- Address security audits from `cargo audit` related to `rustls-webpki` (`RUSTSEC-2026-0098`, `RUSTSEC-2026-0099`) and `rand` (`RUSTSEC-2026-0097`).

---

## [rumqttc-next 0.29.0] - 27-03-2026

### Added
- `rumqttc`: Add `Broker`-based first-class Unix domain socket and websocket construction, plus `unix:///...` URL parsing on Unix targets.
### Changed
- `rumqttc`: Secure endpoint schemes are no longer implicit transport selectors. Configure `mqtts://` / `ssl://` and secure websockets explicitly with `MqttOptions::set_transport(...)`; `Broker::websocket(...)` now accepts only `ws://...`.
- `rumqttc`: Refactor CONNECT authentication to version-specific public `ConnectAuth` enums and make auth field presence explicit instead of inferring it from empty strings or bytes.
  `MqttOptions` now stores/exposes auth via `set_auth(...)`, `auth()`, `clear_auth()`, `set_username(...)`, and `set_credentials(...)`.
  MQTT 5 also adds `set_password(...)` because password-only CONNECT auth is spec-valid there, while MQTT 3.1.1 keeps the stricter username/password dependency.
  CONNECT passwords continue to use `bytes::Bytes` / `Into<Bytes>` and now round-trip correctly as MQTT binary data, including embedded `NUL` bytes, non-UTF-8 bytes, and explicitly empty passwords.
  This is a user-visible API break: the old `Option<Login>` / `credentials()` shape has been replaced by `ConnectAuth`.
### Deprecated
### Removed
### Fixed
- `rumqttc`: Avoid eager default TLS/WSS initialization during option construction so manual-provider/custom-TLS setups under `use-rustls-no-provider` no longer fail before `set_transport(...)` can be applied.
### Security

---

## [rumqttc-next 0.28.0] - 23-03-2026

### Added
- `rumqttc` v4/v5: Add `set_read_batch_size(usize)` and `read_batch_size()` on `MqttOptions` to configure network read batching; default of `0` enables adaptive batching based on inflight/pending load.
- `rumqttc` v4/v5: Add `set_max_request_batch(usize)` and `max_request_batch()` on `MqttOptions` to control how many queued requests are processed per eventloop iteration (higher values can improve throughput by batching writes/flushes).
- `rumqttc` v4/v5 websocket transport: Add `set_fallible_request_modifier(...)` on `MqttOptions` to support request modifiers that return `Result<http::Request<()>, E>`; errors now surface as `ConnectionError::RequestModifier`.
- `rumqttc` v4/v5 async clients: Add opt-in tracked publish APIs (`publish_tracked` variants) that return `PublishNotice` and resolve on QoS milestones (`flush` for QoS0, `PUBACK` for QoS1, `PUBCOMP` for QoS2).
- `rumqttc` v4/v5 eventloops: Add public `EventLoop::reset_session_state()` and `EventLoop::drain_pending_as_failed(reason) -> usize` plus new `NoticeFailureReason` for controlled pending/session failure handling.
- `rumqttc` v4/v5 state: Add tracked request queue helpers `tracked_subscribe_len`, `tracked_unsubscribe_len`, `tracked_requests_is_empty`, and `drain_tracked_requests_as_failed(reason) -> usize`.
### Changed
- Split the client package into protocol-specific crates: `rumqttc-v4` (MQTT 3.1.1) and `rumqttc-v5` (MQTT 5), and removed the combined `rumqttc-next` package.
- Updated workspace tooling, CI, and benchmark dependencies to target the new protocol crates directly.
- `rumqttc` v5: Change connect timeout API from seconds-based `connection_timeout()`/`set_connection_timeout(u64)` to `Duration`-based `connect_timeout()`/`set_connect_timeout(Duration)`, and update internal connect timeout handling accordingly.
- `rumqttc` v4: Change `mqttbytes::v4::Publish.topic` from `String` to `bytes::Bytes`, reducing topic allocation/copy overhead in packet decode/encode paths (topic UTF-8 validation is still enforced).
- `rumqttc` v4/v5: Replace publish API bound `Topic` with `Into<PublishTopic>`, restoring support for common string inputs like `&String` and `Cow<'_, str>` while preserving `ValidatedTopic` fast-path behavior.
### Deprecated
### Removed
- `rumqttc` v4: Remove `Outgoing::Auth` from MQTT 3.1.1 outgoing events.
- `rumqttc-core`: Remove `Transport`; use `rumqttc-v4::Transport` for MQTT 3.1.1 and
  `rumqttc-v5::Transport` for MQTT 5.
### Fixed
- `rumqttc` v4/v5: Avoid panicking when applying TCP socket send/recv buffer sizes; these configuration failures now return an error from connect setup.
- `rumqttc` v4/v5: Restore cross-crate rustls provider isolation so mixed builds (`rumqttc-v4/use-rustls-ring` with `rumqttc-v5/use-rustls-aws-lc`, and vice versa) compile successfully.
- `rumqttc` v4/v5: Fix mixed-backend builds so WSS honors the selected `TlsConfiguration` backend and no longer fails when one crate uses rustls while the other enables native-tls.
- `rumqttc` v4/v5: Make `Transport::{tls_with_default_config,wss_with_default_config}` choose defaults from each crate's enabled TLS features instead of leaking shared-core defaults across crates.
- `rumqttc` transport core: Remove ambiguous dual-backend `TlsConfiguration::default()` behavior; mixed-backend callers now select backend explicitly via `default_rustls`/`default_native` or explicit `TlsConfiguration` variants.
- `rumqttc` v4: Reject client-side publish requests with empty topic names (MQTT 3.1.1 Topic Name must be at least one character).
- `rumqttc` v4 codec: Enforce strict MQTT 3.1.1 fixed-header flag validation while decoding packets (invalid reserved/required flag patterns are now rejected).
- `rumqttc` v4 CONNECT/CONNACK: Enforce stricter 3.1.1 packet validation (CONNECT reserved/password-username flag rules and CONNACK remaining-length/session-present flag rules).
- `rumqttc` v4 PUBLISH: Reject packets with empty Topic Name or wildcard characters in Topic Name during decode/encode.
- `rumqttc` v4 ACK codecs: Enforce strict decode/encode validation for PUBACK/PUBREC/PUBREL/PUBCOMP (`remaining_len == 2`, non-zero packet identifier).
- `rumqttc` v4 SUBSCRIBE: Reject payload entries with non-zero reserved subscription option bits during decode.
- `rumqttc` v4 PUBLISH: Reject QoS0 packets with DUP set during decode/encode.
- `rumqttc` v5: Reject client-side publish requests with an empty topic unless `PublishProperties.topic_alias` is present and non-zero.
### Security
- `rumqttc` `auth-scram`: switch SCRAM backend dependency from `scram` to `scram-2`, removing `ring` `<0.17` from that feature path.
- `cargo-audit`: add temporary ignore for `RUSTSEC-2026-0009` in `.cargo/audit.toml`; advisory is currently reachable via `rcgen` dev-dependency path and fixed `time` requires Rust `1.88+` (above current MSRV `1.85`).

---

## [rumqttc 0.27.0] - 19-02-2026

### Added
- `rumqttc`: Add `use-rustls-aws-lc` and `use-rustls-ring` feature flags for explicit rustls crypto provider selection
(see security note)
### Changed
- `rumqttc`: Make `use-rustls` default to the `aws-lc` rustls provider.
- `rumqttc`: Replace docs.rs `all-features` configuration with an explicit non-conflicting feature list.
- `rumqttc` WebSocket transport: Replaced `ws_stream_tungstenite` with `async-tungstenite` native `ByteReader`/`ByteWriter` via `WsAdapter`; `ws_stream_tungstenite` is no longer a dependency and public websocket APIs remain unchanged.
- `rumqttc`: Migrated workspace and member crates to Rust Edition 2024
- `rumqttc`: Bumped MSRV to 1.85 (2024 Edition)
- `rumqttc (dev)`: WSS integration tests
- `rumqttc (dev)`: Added `rcgen` development dependency
- `rumqttc (dev)`: bumped `rand` to 0.10
### Deprecated
### Removed
### Fixed
- `rumqttc`: Add a compile-time guard that rejects enabling both `use-rustls-aws-lc` and `use-rustls-ring`.
- `rumqttc`: Renamed crate from `rumqttc_next` back to `rumqttc`.
### Security
- In `0.26.1`, the crate user would have to specify `ring` or `aws-lc-rs` explicitly as a dependency for `rustls` to use them.


---

## [rumqttc 0.26.1] - 16-02-2026

### Added
### Changed
- Migrated from deprecated `rustls-pemfile` to `rustls-pki-types` PEM parsing API
### Deprecated
### Removed
### Fixed
### Security


---

## [rumqttc 0.26.0] - 16-02-2026

### Added
* Add `v5::ValidatedTopic` and `v5::InvalidTopic` for one-time topic validation and reuse across publish APIs.
* Add AsyncReadWrite trait with conditional compilation for websocket feature to allow proper trait bounds depending on websocket feature usage.
### Changed
* Make v5 publish APIs accept `v5::Topic` and support skipping repeated validation when using `v5::ValidatedTopic`.
* Reduce intermediate topic conversions/copies in v4/v5 publish client paths by passing owned topic strings directly into publish packet constructors.
* Add `v5::MqttOptions::set_incoming_packet_size_limit` and `v5::MqttOptions::set_unlimited_incoming_packet_size` as the preferred v5 APIs for incoming packet size behavior (planned for `0.25.2`).
* Apply broad Clippy `pedantic`/`nursery` cleanup across `rumqttc` internals with targeted refactors in v4/v5 packet encoding, eventloop setup, and state-machine handlers.
* Make `v5::ClientError` store boxed requests to reduce `Result<_, ClientError>` footprint across publish/subscribe APIs.
* Change v4/v5 `MqttOptions::set_keep_alive` to accept `u16` seconds (MQTT wire-level keepalive units), including `0` to disable automatic keep-alive pings.
* Update v5 disconnect request plumbing to use `Request::Disconnect(Disconnect)` so disconnect reason code/properties are propagated end-to-end.
### Deprecated
### Removed
### Fixed 
* Derive `Eq` and `PartialEq` for `client::ClientError` to make downstream error assertions easier in tests.
* Harden integer conversion paths used in keepalive and packet serialization to avoid silent truncation.
* Fix v5 auth continuation lock-scrutinee lifetime pattern to avoid holding lock guard longer than necessary.
* Tighten helper signatures/ownership in state handlers and packet helpers (fewer unnecessary mutable/value parameters).
* Improve debug output behavior for `MqttOptions` manual `Debug` impls via non-exhaustive finishing.
* Clear collision state on reconnection with clean session.
* Preserve MQTT v5 DISCONNECT properties on the wire for `disconnect_with_properties` and `try_disconnect_with_properties`.
* Restore `EventLoop::new` API compatibility while allowing `AsyncClient::new` event loops to terminate with `ConnectionError::RequestsDone` when all client handles are dropped.
* Clarify shutdown semantics: `disconnect()`/`try_disconnect()` performs MQTT graceful shutdown (sends DISCONNECT), while dropping all clients ends polling with `ConnectionError::RequestsDone` without implicit DISCONNECT.
### Security


---

## [rumqttc 0.25.1] - 21-11-2025

### Added
* `use-rustls-no-provider` feature flag to allow choosing crypto backend without being forced to compile `aws_lc_rs`

### Changed
### Deprecated
### Removed
### Fixed 
* Fixed broken websocket feature in rumqttc-0.25.0

### Security


---

## [rumqttc 0.25.0] - 09-10-2025

### Added

* `size()` method on `Packet` calculates size once serialized.
* `read()` and `write()` methods on `Packet`.
* `ConnectionAborted` variant on `StateError` type to denote abrupt end to a connection
* `set_session_expiry_interval` and `session_expiry_interval` methods on `MqttOptions`.
* `Auth` packet as per MQTT5 standards
* Allow configuring  the `nodelay` property of underlying TCP client with the `tcp_nodelay` field in `NetworkOptions`
* `set_client_id` method on `MqttOptions`

### Changed

* rename `N` as `AsyncReadWrite` to describe usage.
* use `Framed` to encode/decode MQTT packets.
* use `Login` to store credentials
* Made `DisconnectProperties` struct public.
* Replace `Vec<Option<u16>>` with `FixedBitSet` for managing packet ids of released QoS 2 publishes and incoming QoS 2 publishes in `MqttState`.
* Accept `native_tls::TlsConnector` as input for `Transport::tls_with_config`.
* Update `thiserror` to `2.0.8`, `tokio-rustls` to `0.26.0`, `rustls-webpki` to `0.102.8`, `rustls-pemfile` to `2.2.0`, `rustls-native-certs` to `0.8.1`, `async-tungstenite` to `0.28.0`, `ws_stream_tungstenite` to `0.14.0`, `native-tls` to `0.2.12` and `tokio-stream` to `0.1.16`.
* Make error types returned by `rumqttc::v5::Connection` public

### Deprecated

### Removed

### Fixed

* Validate filters while creating subscription requests.
* Make v4::Connect::write return correct value
* Ordering of `State.events` related to `QoS > 0` publishes
* Filter PUBACK in pending save requests to fix unexpected PUBACK sent to reconnected broker.
* Resume session only if broker sends `CONNACK` with `session_present == 1`.
* Remove v5 PubAck/PubRec/PubRel/PubComp/Sub/Unsub failures from `StateError` and log warnings on these failures.
* MQTTv5: Allow keep alive values in `0..=65535` seconds (including `0`)

### Security

---

## [rumqttc 0.24.0] - 27-02-2024

### Added
- Expose `EventLoop::clean` to allow triggering shutdown and subsequent storage of pending requests
- Support for all variants of TLS key formats currently supported by Rustls: `PKCS#1`, `PKCS#8`, `RFC5915`. In practice we should now support all RSA keys and ECC keys in `DER` and `SEC1` encoding. Previously only `PKCS#1` and `PKCS#8` where supported.
- TLS Error variants: `NoValidClientCertInChain`, `NoValidKeyInChain`.
- Drain `Request`s, which weren't received by eventloop, from channel and put them in pending while doing cleanup to prevent data loss.
- websocket request modifier for v4 client
- Surfaced `AsyncClient`'s `from_senders` method to the `Client` as `from_sender`

### Changed
- `MqttOptions::new` now accepts empty client id.
- `MqttOptions::set_clean_session` now panics if client ID is empty and `clean_session` flag is set to false.
- Synchronous client methods take `&self` instead of `&mut self` (#646)
- Removed the `Key` enum: users do not need to specify the TLS key variant in the `TlsConfiguration` anymore, this is inferred automatically.
To update your code simply remove `Key::ECC()` or `Key::RSA()` from the initialization.
- certificate for client authentication is now optional while using native-tls. `der` & `password` fields are replaced by `client_auth`.
- Make v5 `RetainForwardRule` public, in order to allow setting it when constructing `Filter` values.
- Use `VecDeque` instead of `IntoIter` to fix unintentional drop of pending requests on `EventLoop::clean` (#780)
- `StateError::IncommingPacketTooLarge` is now `StateError::IncomingPacketTooLarge`.
- Update `tokio-rustls` to `0.25.0`, `rustls-native-certs` to `0.7.0`, `rustls-webpki` to `0.102.1`,
  `rusttls-pemfile` to `2.0.0`, `async-tungstenite` to `0.24.0`, `ws_stream_tungstenite` to `0.12.0`
  and `http` to `1.0.0`. This is a breaking change as types from some of these crates are part of
  the public API.

### Deprecated

### Removed

### Fixed
- Lowered the MSRV to 1.64.0
- Request modifier function should be Send and Sync and removed unnecessary Box

### Security

---

## [rumqttc 0.23.0] - 10-10-2023

### Added
- Added `bind_device` to `NetworkOptions` to enable `TCPSocket.bind_device()`
- Added `MqttOptions::set_request_modifier` for setting a handler for modifying a websocket request before sending it.

### Changed

### Deprecated

### Removed

### Fixed
- Allow keep alive values <= 5 seconds (#643)
- Verify "mqtt" is present in websocket subprotocol header.

### Security
- Remove dependency on webpki. [CVE](https://rustsec.org/advisories/RUSTSEC-2023-0052)
- Removed dependency vulnerability, see [rustsec](https://rustsec.org/advisories/RUSTSEC-2023-0065). Update of `tungstenite` dependency.

---

## [rumqttc 0.22.0] - 07-06-2023

### Added
- Added `outgoing_inflight_upper_limit` to MQTT5 `MqttOptions`. This sets the upper bound for the number of outgoing publish messages (#615)
- Added support for HTTP(s) proxy (#608)
    - Added `proxy` feature gate
    - Refactored `eventloop::network_connect` to allow setting proxy
    - Added proxy options to `MqttOptions`
- Update `rustls` to `0.21` and `tokio-rustls` to `0.24` (#606)
    - Adds support for TLS certificates containing IP addresses
    - Adds support for RFC8446 C.4 client tracking prevention

### Changed
- `MqttState::new` takes `max_outgoing_packet_size` which was set in `MqttOptions` but not used (#622)

### Deprecated

### Removed

### Fixed
- Enforce `max_outgoing_packet_size` on v4 client (#622)

### Security

## [rumqttc 0.21.0] - 01-05-2023

### Added
- Added support for MQTT5 features to v5 client
    - Refactored v5::mqttbytes to use associated functions & include properties
    - Added new API's on v5 client for properties, eg `publish_with_props` etc
    - Refactored `MqttOptions` to use `ConnectProperties` for some fields
    - Other minor changes for MQTT5

### Changed
- Remove `Box` on `Event::Incoming`

### Deprecated

### Removed
- Removed dependency on pollster

### Fixed
- Fixed v5::mqttbytes `Connect` packet returning wrong size on `write()`
    - Added tests for packet length for all v5 packets

### Security


## [rumqttc 0.20.0] - 17-01-2023

### Added
- `NetworkOptions` added to provide a way to configure low level network configurations (#545)

### Changed
- `options` in `Eventloop` now is called `mqtt_options` (#545)
- `ConnectionError` now has specific variant for type of `Timeout`, `FlushTimeout` and `NetworkTimeout` instead of generic `Timeout` for both (#545)
- `conn_timeout` is moved into `NetworkOptions` (#545)
