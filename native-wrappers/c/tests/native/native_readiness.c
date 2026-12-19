#include "native_common.h"
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#if defined(_WIN32)
#include <windows.h>
#else
#include <errno.h>
#include <poll.h>
#include <time.h>
#include <unistd.h>
#endif

#define CLIENTS 12
#define OVERFLOW_TIMEOUT_MS 1000u

static void wait_context(rumqttc_notification_context_t *context, uint32_t timeout_ms) {
#if defined(_WIN32)
  void *handle = NULL;
  /* ERROR_OUT_SUCCESS: rumqttc_notification_borrowed_windows_handle */
  CHECK(rumqttc_notification_borrowed_windows_handle(context, &handle, NULL));
  REQUIRE(WaitForSingleObject((HANDLE)handle, timeout_ms) == WAIT_OBJECT_0);
#else
  int32_t fd = -1;
  struct pollfd descriptor;
  /* ERROR_OUT_SUCCESS: rumqttc_notification_borrowed_posix_fd */
  CHECK(rumqttc_notification_borrowed_posix_fd(context, &fd, NULL));
  descriptor.fd = fd;
  descriptor.events = POLLIN;
  descriptor.revents = 0;
  int result;
  do { result = poll(&descriptor, 1, (int)timeout_ms); } while (result < 0 && errno == EINTR);
  REQUIRE(result == 1 && (descriptor.revents & POLLIN) != 0);
#endif
}

static void exercise(rumqttc_protocol_t protocol, int shared) {
  rumqttc_notification_context_t *context = NULL, *retained = NULL;
  rumqttc_execution_context_t *execution = NULL;
  rumqttc_client_t *clients[CLIENTS] = {0};
  rumqttc_pending_admission_t *pending[CLIENTS] = {0};
  rumqttc_first_connection_t *connections[CLIENTS] = {0};
  rumqttc_notification_key_t connection_keys[CLIENTS];
  unsigned connected = 0;
  rumqttc_completion_t *completions[CLIENTS] = {0};
  rumqttc_notification_key_t event_keys[CLIENTS], pending_keys[CLIENTS], completion_keys[CLIENTS];
  rumqttc_notification_key_t invalid = {UINT64_MAX, UINT64_MAX};
  rumqttc_notification_status_t status = RUMQTTC_NOTIFICATION_STATUS_INIT;
  unsigned completed = 0;
  unsigned invalidated = 0;
  uint32_t ready = 99;
  uint64_t deadline = native_monotonic_ms() + NATIVE_DEADLINE_MS;
  /* ERROR_OUT_FAILURE: rumqttc_notification_context_new */
  REQUIRE(rumqttc_notification_context_new(NULL, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_context_new */
  CHECK(rumqttc_notification_context_new(NULL, &context, NULL));
  /* ERROR_OUT_FAILURE: rumqttc_notification_context_retain */
  REQUIRE(rumqttc_notification_context_retain(NULL, &retained, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_context_retain */
  CHECK(rumqttc_notification_context_retain(context, &retained, NULL));
  rumqttc_notification_context_release(context);
  context = retained;
  /* ERROR_OUT_FAILURE: rumqttc_notification_context_status */
  REQUIRE(rumqttc_notification_context_status(NULL, &status, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_context_status */
  CHECK(rumqttc_notification_context_status(context, &status, NULL));
  REQUIRE(status.state == RUMQTTC_NOTIFICATION_OPEN && status.capacity == 1024 && status.signal_error == 0);
  /* ERROR_OUT_FAILURE: rumqttc_notification_prepare_wait */
  REQUIRE(rumqttc_notification_prepare_wait(NULL, &ready, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_prepare_wait */
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready == 0);
  /* ERROR_OUT_FAILURE: rumqttc_notification_context_try_join */
  REQUIRE(rumqttc_notification_context_try_join(context, NULL) == RUMQTTC_WOULD_BLOCK);
  /* ERROR_OUT_FAILURE: rumqttc_notification_register_events */
  REQUIRE(rumqttc_notification_register_events(context, NULL, 0, &invalid, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_FAILURE: rumqttc_notification_register_completion */
  REQUIRE(rumqttc_notification_register_completion(context, NULL, 0, &invalid, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_FAILURE: rumqttc_notification_register_pending_admission */
  REQUIRE(rumqttc_notification_register_pending_admission(context, NULL, 0, &invalid, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_FAILURE: rumqttc_notification_register_first_connection */
  REQUIRE(rumqttc_notification_register_first_connection(context, NULL, 0, &invalid, NULL) == RUMQTTC_INVALID_ARGUMENT);
  invalid.slot = UINT64_MAX; invalid.generation = UINT64_MAX;
  /* ERROR_OUT_FAILURE: rumqttc_notification_acknowledge */
  REQUIRE(rumqttc_notification_acknowledge(context, invalid, 1, NULL) == RUMQTTC_INVALID_STATE);
  /* ERROR_OUT_FAILURE: rumqttc_notification_deregister */
  REQUIRE(rumqttc_notification_deregister(context, invalid, NULL) == RUMQTTC_INVALID_STATE);
  if (shared) CHECK(rumqttc_execution_context_new(NULL, &execution, NULL));
  for (unsigned i = 0; i < CLIENTS; ++i) {
    rumqttc_config_t *config = NULL;
    rumqttc_publish_options_t options = native_publish_options(RUMQTTC_QOS_1);
    char id[64];
    REQUIRE(snprintf(id, sizeof(id), "native-readiness-%u-%d-%u", (unsigned)protocol, shared, i) > 0);
    CHECK(rumqttc_config_new(protocol, &config, NULL));
    CHECK(rumqttc_config_set_broker(config, native_string("127.0.0.1"), native_test_port(), NULL));
    CHECK(rumqttc_config_set_client_id(config, native_string(id), NULL));
    if (execution != NULL) CHECK(rumqttc_config_set_execution_context(config, execution, NULL));
    CHECK(rumqttc_client_start(config, &clients[i], NULL));
    rumqttc_config_destroy(config);
    CHECK(rumqttc_client_first_connection(clients[i], &connections[i], NULL));
    /* ERROR_OUT_SUCCESS: rumqttc_notification_register_first_connection */
    CHECK(rumqttc_notification_register_first_connection(context, connections[i], i, &connection_keys[i], NULL));
    /* ERROR_OUT_SUCCESS: rumqttc_notification_register_events */
    CHECK(rumqttc_notification_register_events(context, clients[i], i, &event_keys[i], NULL));
    CHECK(rumqttc_client_publish_deferred(clients[i], native_string("rumqttc/native/readiness"),
        native_bytes((const uint8_t *)"hello", 5), &options, &pending[i], NULL));
    /* ERROR_OUT_SUCCESS: rumqttc_notification_register_pending_admission */
    CHECK(rumqttc_notification_register_pending_admission(context, pending[i], i, &pending_keys[i], NULL));
  }
  while (completed != CLIENTS || connected != CLIENTS) {
    rumqttc_notification_ready_t entries[4];
    size_t count = 99;
    /* ERROR_OUT_FAILURE: rumqttc_notification_collect */
    REQUIRE(rumqttc_notification_collect(context, NULL, sizeof(entries[0]), 4, &count, NULL) == RUMQTTC_INVALID_ARGUMENT);
    REQUIRE(count == 0);
    rumqttc_status_t result = rumqttc_notification_collect(context, entries, sizeof(entries[0]), 4, &count, NULL);
    REQUIRE(result == RUMQTTC_OK || result == RUMQTTC_WOULD_BLOCK);
    REQUIRE(native_monotonic_ms() < deadline);
    if (result == RUMQTTC_OK) {
      /* ERROR_OUT_SUCCESS: rumqttc_notification_collect */
      for (size_t j = 0; j < count; ++j) {
        rumqttc_notification_ready_t *entry = &entries[j];
        unsigned i = (unsigned)entry->tag;
        REQUIRE(i < CLIENTS);
        if (entry->source_kind == RUMQTTC_NOTIFICATION_EVENTS) {
          for (;;) {
            rumqttc_event_t *event = NULL;
            rumqttc_status_t received = rumqttc_client_event_try_recv(clients[i], &event, NULL);
            if (received == RUMQTTC_WOULD_BLOCK) break;
            REQUIRE(received == RUMQTTC_OK);
            rumqttc_event_destroy(event);
          }
          /* ERROR_OUT_SUCCESS: rumqttc_notification_acknowledge */
          CHECK(rumqttc_notification_acknowledge(context, entry->key, entry->revision, NULL));
        } else if (entry->source_kind == RUMQTTC_NOTIFICATION_FIRST_CONNECTION) {
          uint32_t state = RUMQTTC_FIRST_CONNECTION_UNOBSERVED;
          CHECK(rumqttc_first_connection_poll(connections[i], &state, NULL, NULL, NULL));
          REQUIRE(state == RUMQTTC_FIRST_CONNECTION_SUCCEEDED);
          CHECK(rumqttc_notification_acknowledge(context, entry->key, entry->revision, NULL));
          ++connected;
        } else if (entry->source_kind == RUMQTTC_NOTIFICATION_PENDING_ADMISSION) {
          uint32_t state = 99;
          CHECK(rumqttc_pending_admission_poll(pending[i], &state, NULL, &completions[i], NULL));
          REQUIRE(state == RUMQTTC_ADMISSION_ADMITTED && completions[i] != NULL);
          /* ERROR_OUT_SUCCESS: rumqttc_notification_deregister */
          CHECK(rumqttc_notification_deregister(context, entry->key, NULL));
          rumqttc_pending_admission_release(pending[i]); pending[i] = NULL;
          /* ERROR_OUT_SUCCESS: rumqttc_notification_register_completion */
          CHECK(rumqttc_notification_register_completion(context, completions[i], i, &completion_keys[i], NULL));
        } else {
          REQUIRE(entry->source_kind == RUMQTTC_NOTIFICATION_COMPLETION);
          CHECK(rumqttc_completion_poll(completions[i], NULL));
          CHECK(rumqttc_notification_acknowledge(context, entry->key, entry->revision, NULL));
          ++completed;
        }
      }
    }
    CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
    if (!ready && (completed != CLIENTS || connected != CLIENTS)) wait_context(context, NATIVE_DEADLINE_MS);
  }
  for (unsigned i = 0; i < CLIENTS; ++i) {
    native_close_destroy(clients[i]); clients[i] = NULL;
    CHECK(rumqttc_completion_poll(completions[i], NULL));
  }
  /* Invalidated event registrations remain available independently of destroyed clients. */
  while (invalidated != CLIENTS) {
    rumqttc_notification_ready_t entry;
    size_t count = 0;
    CHECK(rumqttc_notification_collect(context, &entry, sizeof(entry), 1, &count, NULL));
    REQUIRE(count == 1 && entry.source_kind == RUMQTTC_NOTIFICATION_EVENTS);
    REQUIRE((entry.flags & RUMQTTC_NOTIFICATION_INVALIDATED) != 0);
    CHECK(rumqttc_notification_acknowledge(context, entry.key, entry.revision, NULL));
    CHECK(rumqttc_notification_deregister(context, entry.key, NULL));
    ++invalidated;
  }
  for (unsigned i = 0; i < CLIENTS; ++i) {
    CHECK(rumqttc_notification_deregister(context, completion_keys[i], NULL));
    rumqttc_completion_destroy(completions[i]);
    uint32_t state = RUMQTTC_FIRST_CONNECTION_UNOBSERVED;
    CHECK(rumqttc_first_connection_poll(connections[i], &state, NULL, NULL, NULL));
    REQUIRE(state == RUMQTTC_FIRST_CONNECTION_SUCCEEDED);
    CHECK(rumqttc_notification_deregister(context, connection_keys[i], NULL));
    rumqttc_first_connection_release(connections[i]);
  }
#if defined(_WIN32)
  void *duplicate = NULL;
  /* ERROR_OUT_FAILURE: rumqttc_notification_borrowed_windows_handle */
  REQUIRE(rumqttc_notification_borrowed_windows_handle(context, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_FAILURE: rumqttc_notification_duplicate_windows_handle */
  REQUIRE(rumqttc_notification_duplicate_windows_handle(context, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_duplicate_windows_handle */
  CHECK(rumqttc_notification_duplicate_windows_handle(context, &duplicate, NULL));
#else
  int32_t duplicate = -1;
  /* ERROR_OUT_FAILURE: rumqttc_notification_borrowed_posix_fd */
  REQUIRE(rumqttc_notification_borrowed_posix_fd(context, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_FAILURE: rumqttc_notification_duplicate_posix_fd */
  REQUIRE(rumqttc_notification_duplicate_posix_fd(context, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_duplicate_posix_fd */
  CHECK(rumqttc_notification_duplicate_posix_fd(context, &duplicate, NULL));
#endif
  /* ERROR_OUT_FAILURE: rumqttc_notification_context_request_close */
  REQUIRE(rumqttc_notification_context_request_close(NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_context_request_close */
  CHECK(rumqttc_notification_context_request_close(context, NULL));
  wait_context(context, NATIVE_DEADLINE_MS);
  /* ERROR_OUT_SUCCESS: rumqttc_notification_context_try_join */
  CHECK(rumqttc_notification_context_try_join(context, NULL));
  CHECK(rumqttc_notification_context_status(context, &status, NULL));
  REQUIRE(status.state == RUMQTTC_NOTIFICATION_QUIESCENT && status.registrations == 0);
  /* The local wait set is no longer used. Duplicates have independent ownership. */
  rumqttc_notification_context_release(context);
#if defined(_WIN32)
  REQUIRE(CloseHandle((HANDLE)duplicate) != 0);
#else
  REQUIRE(close(duplicate) == 0);
#endif
  if (execution != NULL) {
    CHECK(rumqttc_execution_context_request_shutdown(execution, NULL));
    CHECK(rumqttc_execution_context_join_timeout_ms(execution, NATIVE_DEADLINE_MS, NULL));
    rumqttc_execution_context_release(execution);
  }
}

static rumqttc_client_t *start_shared_client(rumqttc_execution_context_t *execution,
                                            rumqttc_protocol_t protocol, const char *id,
                                            uint32_t event_capacity) {
  rumqttc_config_t *config = NULL;
  rumqttc_client_t *client = NULL;
  CHECK(rumqttc_config_new(protocol, &config, NULL));
  CHECK(rumqttc_config_set_broker(config, native_string("127.0.0.1"), native_test_port(), NULL));
  CHECK(rumqttc_config_set_client_id(config, native_string(id), NULL));
  CHECK(rumqttc_config_set_keep_alive_seconds(config, 0, NULL));
  CHECK(rumqttc_config_set_emit_outgoing_events(config, 0, NULL));
  CHECK(rumqttc_config_set_event_capacity(config, event_capacity, NULL));
  CHECK(rumqttc_config_set_event_delivery_timeout_ms(config, OVERFLOW_TIMEOUT_MS, NULL));
  CHECK(rumqttc_config_set_execution_context(config, execution, NULL));
  CHECK(rumqttc_client_start(config, &client, NULL));
  rumqttc_config_destroy(config);
  rumqttc_event_destroy(native_wait_event(client, RUMQTTC_EVENT_CONNECTED));
  return client;
}

static rumqttc_diagnostics_status_t diagnostic_status(rumqttc_client_t *client) {
  rumqttc_diagnostics_snapshot_t *snapshot = NULL;
  rumqttc_diagnostics_status_t status = RUMQTTC_DIAGNOSTICS_STATUS_INIT;
  CHECK(rumqttc_client_diagnostics_snapshot(client, &snapshot, NULL));
  CHECK(rumqttc_diagnostics_snapshot_status(snapshot, &status, NULL));
  rumqttc_diagnostics_snapshot_destroy(snapshot);
  return status;
}

static uint64_t monotonic_ns(void) {
#if defined(_WIN32)
  LARGE_INTEGER ticks, frequency;
  REQUIRE(QueryPerformanceCounter(&ticks) && QueryPerformanceFrequency(&frequency));
  return (uint64_t)((double)ticks.QuadPart * 1000000000.0 / (double)frequency.QuadPart);
#else
  struct timespec now;
  REQUIRE(clock_gettime(CLOCK_MONOTONIC, &now) == 0);
  return (uint64_t)now.tv_sec * UINT64_C(1000000000) + (uint64_t)now.tv_nsec;
#endif
}

typedef struct {
  atomic_ullong released_ns;
} inflight_release;

static void record_inflight_release(void *userdata, const uint8_t *data, size_t len) {
  inflight_release *release = userdata;
  unsigned long long unset = 0;
  REQUIRE(len == 1 && data[0] == 42);
  REQUIRE(atomic_compare_exchange_strong(&release->released_ns, &unset, (unsigned long long)monotonic_ns()));
}

static void check_peer_ack_before_teardown(rumqttc_client_t *peer, uint64_t released_ns) {
  REQUIRE(released_ns != 0);
  uint64_t deadline = native_monotonic_ms() + NATIVE_DEADLINE_MS;
  for (;;) {
    /* The peer's last native capture follows its PUBACK. Bracket the age sample
     * on the release callback's clock and retry if the bounds straddle teardown. */
    uint64_t before = monotonic_ns();
    rumqttc_diagnostics_status_t peer_status = diagnostic_status(peer);
    uint64_t after = monotonic_ns();
    REQUIRE((peer_status.flags & RUMQTTC_DIAGNOSTICS_STATUS_NATIVE_PRESENT) != 0);
    REQUIRE(before >= released_ns);
    if (peer_status.native_age_ns > after - released_ns) return;
    REQUIRE(peer_status.native_age_ns > before - released_ns);
    REQUIRE(native_monotonic_ms() < deadline);
  }
}

static void terminal_publication_wakes_armed_waiter(rumqttc_client_t *client) {
  rumqttc_notification_context_t *context = NULL;
  rumqttc_notification_key_t events;
  rumqttc_event_t *event = NULL;
  uint32_t ready = 1;
  CHECK(rumqttc_notification_context_new(NULL, &context, NULL));
  CHECK(rumqttc_notification_register_events(context, client, 0, &events, NULL));
  REQUIRE(rumqttc_client_event_try_recv(client, &event, NULL) == RUMQTTC_WOULD_BLOCK);
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready == 0);

  /* Only the driver's terminal publication can signal this armed context. */
  CHECK(rumqttc_client_close_now_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  wait_context(context, NATIVE_DEADLINE_MS);
  rumqttc_notification_ready_t terminal;
  size_t count = 0;
  CHECK(rumqttc_notification_collect(context, &terminal, sizeof(terminal), 1, &count, NULL));
  REQUIRE(count == 1 && terminal.source_kind == RUMQTTC_NOTIFICATION_EVENTS && terminal.flags == 0 &&
          terminal.key.slot == events.slot && terminal.key.generation == events.generation);
  CHECK(rumqttc_client_event_try_recv(client, &event, NULL));
  rumqttc_event_kind_t kind;
  CHECK(rumqttc_event_kind(event, &kind));
  REQUIRE(kind == RUMQTTC_EVENT_IMMEDIATE_SHUTDOWN);
  rumqttc_event_destroy(event);

  CHECK(rumqttc_notification_acknowledge(context, terminal.key, terminal.revision, NULL));
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready == 0);
  CHECK(rumqttc_notification_context_request_close(context, NULL));
  CHECK(rumqttc_notification_context_try_join(context, NULL));
  rumqttc_notification_context_release(context);
}

static void stalled_reactor_preserves_peer_progress(rumqttc_protocol_t protocol) {
  enum { COMPLETIONS = 8, REGISTRATIONS = COMPLETIONS + 1 };
  const char *stalled_id = protocol == RUMQTTC_PROTOCOL_V4 ? "readiness-stalled-v4" : "readiness-stalled-v5";
  rumqttc_execution_context_t *execution = NULL;
  rumqttc_execution_options_t execution_options = RUMQTTC_EXECUTION_OPTIONS_INIT;
  execution_options.worker_threads = 1;
  CHECK(rumqttc_execution_context_new(&execution_options, &execution, NULL));
  rumqttc_client_t *stalled = start_shared_client(execution, protocol, stalled_id, 1);
  rumqttc_client_t *peer = start_shared_client(execution, protocol, "readiness-stalled-peer", 64);

  rumqttc_notification_context_t *context = NULL;
  rumqttc_notification_options_t options = RUMQTTC_NOTIFICATION_OPTIONS_INIT;
  rumqttc_notification_key_t events;
  options.capacity = REGISTRATIONS;
  CHECK(rumqttc_notification_context_new(&options, &context, NULL));
  CHECK(rumqttc_notification_register_events(context, stalled, 0, &events, NULL));
  uint32_t ready = 1;
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready == 0);

  /* Keep a payload owned solely by the stalled driver until it drops its in-flight publish. */
  inflight_release release;
  atomic_init(&release.released_ns, 0);
  static const uint8_t held_payload[] = {42};
  rumqttc_publish_buffer_t *held = NULL;
  rumqttc_publish_options_t qos1 = native_publish_options(RUMQTTC_QOS_1);
  uint64_t held_id = 0;
  CHECK(rumqttc_publish_buffer_create(native_bytes(held_payload, sizeof(held_payload)),
                                      record_inflight_release, &release, &held, NULL));
  CHECK(rumqttc_client_try_publish_buffer(stalled, native_string("native/readiness/hold"), held, &qos1, &held_id, NULL));
  rumqttc_publish_buffer_release(held);

  rumqttc_publish_options_t qos0 = native_publish_options(RUMQTTC_QOS_0);
  uint64_t trigger = 0;
  CHECK(rumqttc_client_try_publish(stalled, native_string("native/readiness/stall"), native_bytes(NULL, 0),
                                   &qos0, &trigger, NULL));
  wait_context(context, NATIVE_DEADLINE_MS);

  /* The first wake marks the full event queue. Leave it and every readiness hint undrained. */
  rumqttc_completion_t *completions[COMPLETIONS] = {NULL};
  for (unsigned i = 0; i < COMPLETIONS; ++i) {
    int last = i == COMPLETIONS - 1;
    if (last) REQUIRE(atomic_load(&release.released_ns) == 0);
    const char *topic = last ? "native/readiness/probe" : "native/readiness/peer";
    rumqttc_notification_key_t key;
    CHECK(rumqttc_client_publish_tracked(peer, native_string(topic), native_bytes(NULL, 0),
                                         &qos1, &completions[i], NULL));
    CHECK(rumqttc_notification_register_completion(context, completions[i], i + 1, &key, NULL));
    native_wait_completion(completions[i], RUMQTTC_COMPLETION_QOS1_ACKNOWLEDGED);
  }
  rumqttc_notification_key_t extra;
  REQUIRE(rumqttc_notification_register_completion(context, completions[0], REGISTRATIONS, &extra, NULL) ==
          RUMQTTC_BACKPRESSURE);
  rumqttc_notification_status_t status = RUMQTTC_NOTIFICATION_STATUS_INIT;
  CHECK(rumqttc_notification_context_status(context, &status, NULL));
  REQUIRE(status.registrations == REGISTRATIONS && status.capacity == REGISTRATIONS && status.signal_error == 0);

  /* Observe termination without freeing the occupied event slot. */
  uint64_t deadline = native_monotonic_ms() + NATIVE_DEADLINE_MS;
  while ((diagnostic_status(stalled).flags & RUMQTTC_DIAGNOSTICS_STATUS_TERMINATED) == 0) {
    REQUIRE(native_monotonic_ms() < deadline);
    native_sleep_ms(1);
  }
  check_peer_ack_before_teardown(peer, (uint64_t)atomic_load(&release.released_ns));
  rumqttc_completion_t *after_overflow = NULL;
  CHECK(rumqttc_client_publish_tracked(peer, native_string("native/readiness/peer"), native_bytes(NULL, 0),
                                       &qos1, &after_overflow, NULL));
  native_wait_completion(after_overflow, RUMQTTC_COMPLETION_QOS1_ACKNOWLEDGED);
  rumqttc_completion_destroy(after_overflow);

  rumqttc_notification_ready_t entries[REGISTRATIONS];
  size_t count = 0;
  CHECK(rumqttc_notification_collect(context, entries, sizeof(entries[0]), REGISTRATIONS, &count, NULL));
  REQUIRE(count == REGISTRATIONS);
  uint8_t observed[REGISTRATIONS] = {0};
  for (size_t i = 0; i < count; ++i) {
    uint64_t tag = entries[i].tag;
    REQUIRE(tag < REGISTRATIONS && !observed[tag] && entries[i].flags == 0);
    observed[tag] = 1;
    REQUIRE(entries[i].source_kind == (tag == 0 ? RUMQTTC_NOTIFICATION_EVENTS : RUMQTTC_NOTIFICATION_COMPLETION));
    CHECK(rumqttc_notification_acknowledge(context, entries[i].key, entries[i].revision, NULL));
  }

  rumqttc_event_t *event = NULL;
  rumqttc_bytes_view_t payload = {NULL, 0};
  CHECK(rumqttc_client_event_try_recv(stalled, &event, NULL));
  CHECK(rumqttc_event_publish(event, NULL, &payload, NULL, NULL, NULL, NULL));
  REQUIRE(payload.len == sizeof("queued") - 1 && memcmp(payload.data, "queued", payload.len) == 0);
  rumqttc_event_destroy(event);

  /* The terminal result must still be discoverable after draining the only queued event. */
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready != 0);
  rumqttc_notification_ready_t terminal;
  CHECK(rumqttc_notification_collect(context, &terminal, sizeof(terminal), 1, &count, NULL));
  REQUIRE(count == 1 && terminal.source_kind == RUMQTTC_NOTIFICATION_EVENTS && terminal.flags == 0 &&
          terminal.key.slot == events.slot && terminal.key.generation == events.generation);
  CHECK(rumqttc_client_event_try_recv(stalled, &event, NULL));
  rumqttc_event_kind_t kind;
  CHECK(rumqttc_event_kind(event, &kind));
  REQUIRE(kind == RUMQTTC_EVENT_DRIVER_TERMINATED);
  rumqttc_error_t *error = NULL;
  rumqttc_string_view_t code = {NULL, 0};
  CHECK(rumqttc_event_disconnected(event, NULL, &error));
  CHECK(rumqttc_error_code(error, &code));
  REQUIRE(code.len == sizeof("EVENT_BUFFER_OVERFLOW") - 1 && memcmp(code.data, "EVENT_BUFFER_OVERFLOW", code.len) == 0);
  rumqttc_error_destroy(error);
  rumqttc_event_destroy(event);

  CHECK(rumqttc_notification_acknowledge(context, terminal.key, terminal.revision, NULL));
  CHECK(rumqttc_notification_prepare_wait(context, &ready, NULL));
  REQUIRE(ready == 0);
  CHECK(rumqttc_notification_deregister(context, events, NULL));
  for (unsigned i = 0; i < COMPLETIONS; ++i) {
    CHECK(rumqttc_completion_poll(completions[i], NULL));
    rumqttc_completion_destroy(completions[i]);
  }
  CHECK(rumqttc_notification_context_request_close(context, NULL));
  CHECK(rumqttc_notification_context_try_join(context, NULL));
  rumqttc_notification_context_release(context);
  CHECK(rumqttc_client_destroy_timeout_ms(stalled, NATIVE_DEADLINE_MS, NULL));
  terminal_publication_wakes_armed_waiter(peer);
  CHECK(rumqttc_client_destroy_timeout_ms(peer, NATIVE_DEADLINE_MS, NULL));
  CHECK(rumqttc_execution_context_request_shutdown(execution, NULL));
  CHECK(rumqttc_execution_context_join_timeout_ms(execution, NATIVE_DEADLINE_MS, NULL));
  rumqttc_execution_context_release(execution);
}

int main(void) {
  if (rumqttc_notification_capabilities() == 0) return 77;
  REQUIRE((rumqttc_library_capabilities() & RUMQTTC_CAP_READINESS) != 0);
  /* Measure before starting client runtimes so exiting threads cannot skew either snapshot. */
  rumqttc_notification_context_t *context = NULL;
  size_t threads_before = native_process_thread_count();
  CHECK(rumqttc_notification_context_new(NULL, &context, NULL));
  size_t threads_after = native_process_thread_count();
  rumqttc_notification_context_release(context);
  REQUIRE(threads_after == threads_before);
  for (unsigned protocol = RUMQTTC_PROTOCOL_V4; protocol <= RUMQTTC_PROTOCOL_V5; ++protocol) {
    for (int shared = 0; shared != 2; ++shared) exercise(protocol, shared);
    stalled_reactor_preserves_peer_progress(protocol);
  }
  return 0;
}
