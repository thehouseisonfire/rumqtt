#include "native_common.h"

#include <stdatomic.h>
#include <stdio.h>
#include <string.h>

static rumqttc_client_t *start(rumqttc_protocol_t protocol, const char *scenario,
                             const rumqttc_reconnect_options_t *options) {
  rumqttc_config_t *config = NULL;
  rumqttc_client_t *client = NULL;
  rumqttc_reconnect_options_t invalid = *options;
  char id[80];
  REQUIRE(snprintf(id, sizeof(id), "native-reconnect-%s-%u", scenario,
                   (unsigned)protocol) > 0);
  CHECK(rumqttc_config_new(protocol, &config, NULL));
  CHECK(rumqttc_config_set_broker(config, native_string("127.0.0.1"),
                                 native_test_port(), NULL));
  CHECK(rumqttc_config_set_client_id(config, native_string(id), NULL));
  CHECK(rumqttc_config_set_reconnect_policy(config, options, NULL));
  invalid.reserved = 1;
  REQUIRE(rumqttc_config_set_reconnect_policy(config, &invalid, NULL) ==
          RUMQTTC_INVALID_ARGUMENT);
  CHECK(rumqttc_client_start(config, &client, NULL));
  rumqttc_config_destroy(config);
  return client;
}

static void expect_code(const rumqttc_error_t *error, const char *code) {
  rumqttc_string_view_t value = {NULL, 0};
  CHECK(rumqttc_error_code(error, &value));
  REQUIRE(value.len == strlen(code) && memcmp(value.data, code, value.len) == 0);
}

static void exhaustion(rumqttc_protocol_t protocol) {
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_client_t *client;
  rumqttc_event_t *event;
  rumqttc_error_t *error = NULL;
  rumqttc_error_t *last = NULL;
  uint8_t present = 0;
  uint64_t cycles = 0, retries = 0;
  options.budget_kind = RUMQTTC_RECONNECT_BUDGET_FINITE;
  options.retry_limit = 2;
  options.initial_delay_ms = options.maximum_delay_ms = 10;
  options.jitter = RUMQTTC_RECONNECT_JITTER_NONE;
  client = start(protocol, "exhaust", &options);
  event = native_wait_event(client, RUMQTTC_EVENT_DRIVER_TERMINATED);
  CHECK(rumqttc_event_disconnected(event, NULL, &error));
  expect_code(error, "RECONNECT_EXHAUSTED");
  CHECK(rumqttc_error_reconnect_exhaustion(error, &present, &cycles, &retries));
  REQUIRE(present && cycles == 3 && retries == 2);
  CHECK(rumqttc_error_reconnect_last_error(error, &last, NULL));
  REQUIRE(last != NULL);
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.mode == RUMQTTC_RECONNECT_CLASSIFIED);
  REQUIRE(diagnostics.cycles_started == 3 && diagnostics.retries_since_reset == 2);
  REQUIRE(diagnostics.stop_reason == RUMQTTC_RECONNECT_STOP_EXHAUSTED);
  rumqttc_event_destroy(event);
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  expect_code(last, "BROKER_REJECTED");
  CHECK(rumqttc_error_reconnect_exhaustion(error, &present, NULL, NULL));
  REQUIRE(present);
  rumqttc_error_destroy(last);
  rumqttc_error_destroy(error);
}

static void backoff_close(rumqttc_protocol_t protocol) {
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_completion_t *observation = NULL;
  rumqttc_error_t *last = NULL;
  rumqttc_event_t *event;
  rumqttc_client_t *client;
  options.initial_delay_ms = options.maximum_delay_ms = 30000;
  options.jitter = RUMQTTC_RECONNECT_JITTER_NONE;
  client = start(protocol, "close", &options);
  event = native_wait_event(client, RUMQTTC_EVENT_DISCONNECTED);
  rumqttc_event_destroy(event);
  CHECK(rumqttc_client_diagnostics_tracked(client, &observation, NULL));
  CHECK(rumqttc_completion_wait_timeout_ms(observation, NATIVE_DEADLINE_MS, NULL));
  CHECK(rumqttc_completion_reconnect_diagnostics(observation, &diagnostics, NULL));
  REQUIRE(diagnostics.phase == RUMQTTC_RECONNECT_PHASE_WAITING);
  REQUIRE(diagnostics.remaining_delay_at_capture_ms > 20000);
  CHECK(rumqttc_completion_reconnect_last_error(observation, &last, NULL));
  REQUIRE(last != NULL);
  CHECK(rumqttc_client_close_now_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == 1 && diagnostics.stop_reason == RUMQTTC_RECONNECT_STOP_SHUTDOWN);
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  CHECK(rumqttc_completion_reconnect_diagnostics(observation, &diagnostics, NULL));
  REQUIRE(diagnostics.phase == RUMQTTC_RECONNECT_PHASE_WAITING);
  expect_code(last, "BROKER_REJECTED");
  rumqttc_error_destroy(last);
  rumqttc_completion_destroy(observation);
}

static void recovery(rumqttc_protocol_t protocol) {
  static const uint8_t payload[] = "recovered";
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_publish_options_t publish = native_publish_options(RUMQTTC_QOS_1);
  rumqttc_completion_t *completion = NULL;
  rumqttc_event_t *event;
  rumqttc_client_t *client;
  options.initial_delay_ms = options.maximum_delay_ms = 10;
  options.jitter = RUMQTTC_RECONNECT_JITTER_NONE;
  client = start(protocol, "recover", &options);
  event = native_wait_event(client, RUMQTTC_EVENT_CONNECTED);
  rumqttc_event_destroy(event);
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == 3 && diagnostics.retries_since_reset == 2);
  CHECK(rumqttc_client_pause_reconnect(client, NULL));
  REQUIRE(rumqttc_client_request_reconnect_attempt(client, NULL) == RUMQTTC_INVALID_STATE);
  CHECK(rumqttc_client_publish_tracked(client, native_string("reconnect"),
                                      native_bytes(payload, sizeof(payload) - 1),
                                      &publish, &completion, NULL));
  CHECK(rumqttc_completion_wait_timeout_ms(completion, NATIVE_DEADLINE_MS, NULL));
  native_close_destroy(client);
  CHECK(rumqttc_completion_wait_timeout_ms(completion, NATIVE_DEADLINE_MS, NULL));
  rumqttc_completion_destroy(completion);
}

static void scheduling(rumqttc_protocol_t protocol) {
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_error_t *error = NULL;
  rumqttc_client_t *client;
  uint8_t paused = 1;
  options.initial_delay_ms = options.maximum_delay_ms = 30000;
  options.jitter = RUMQTTC_RECONNECT_JITTER_NONE;
  options.budget_kind = RUMQTTC_RECONNECT_BUDGET_FINITE;
  options.retry_limit = 2;
  client = start(protocol, "schedule", &options);
  rumqttc_event_destroy(native_wait_event(client, RUMQTTC_EVENT_DISCONNECTED));

  /* ERROR_OUT_FAILURE: rumqttc_client_reconnect_paused */
  REQUIRE(rumqttc_client_reconnect_paused(NULL, &paused, NULL) == RUMQTTC_INVALID_ARGUMENT);
  REQUIRE(paused == 0);
  REQUIRE(rumqttc_client_reconnect_paused(client, NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_client_pause_reconnect */
  CHECK(rumqttc_client_pause_reconnect(client, NULL));
  /* ERROR_OUT_SUCCESS: rumqttc_client_reconnect_paused */
  CHECK(rumqttc_client_reconnect_paused(client, &paused, NULL));
  REQUIRE(paused == 1);
  /* ERROR_OUT_SUCCESS: rumqttc_client_request_reconnect_attempt */
  CHECK(rumqttc_client_request_reconnect_attempt(client, NULL));
  rumqttc_event_destroy(native_wait_event(client, RUMQTTC_EVENT_DISCONNECTED));
  CHECK(rumqttc_client_reconnect_paused(client, &paused, NULL));
  REQUIRE(paused == 1);
  /* ERROR_OUT_SUCCESS: rumqttc_client_resume_reconnect */
  CHECK(rumqttc_client_resume_reconnect(client, NULL));
  CHECK(rumqttc_client_reconnect_paused(client, &paused, NULL));
  REQUIRE(paused == 0);
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == 2 && diagnostics.retries_since_reset == 1);
  REQUIRE(diagnostics.remaining_delay_at_capture_ms > 20000);
  CHECK(rumqttc_client_request_reconnect_attempt(client, NULL));
  rumqttc_event_destroy(native_wait_event(client, RUMQTTC_EVENT_DRIVER_TERMINATED));
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == 3 && diagnostics.retries_since_reset == 2);
  REQUIRE(diagnostics.stop_reason == RUMQTTC_RECONNECT_STOP_EXHAUSTED);

  /* ERROR_OUT_FAILURE: rumqttc_client_pause_reconnect */
  REQUIRE(rumqttc_client_pause_reconnect(client, NULL) == RUMQTTC_INVALID_STATE);
  /* ERROR_OUT_FAILURE: rumqttc_client_resume_reconnect */
  REQUIRE(rumqttc_client_resume_reconnect(client, NULL) == RUMQTTC_INVALID_STATE);
  /* ERROR_OUT_FAILURE: rumqttc_client_request_reconnect_attempt */
  REQUIRE(rumqttc_client_request_reconnect_attempt(client, NULL) == RUMQTTC_INVALID_STATE);
  REQUIRE(rumqttc_client_request_reconnect_attempt(client, &error) == RUMQTTC_INVALID_STATE);
  REQUIRE(error != NULL);
  rumqttc_error_destroy(error);
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
}

static void authentication(rumqttc_protocol_t protocol) {
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_client_t *client = start(protocol, "auth", &options);
  rumqttc_event_t *event = native_wait_event(client, RUMQTTC_EVENT_DRIVER_TERMINATED);
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == 1 && diagnostics.stop_reason == RUMQTTC_RECONNECT_STOP_TERMINAL_FAILURE);
  rumqttc_event_destroy(event);
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
}

enum outcome { STOP, EXHAUST, TIMEOUT_REPLY, ABANDON, CANCEL, AUTH };

struct retry_owner {
  rumqttc_protocol_t protocol;
  enum outcome outcome;
  atomic_uint calls;
  atomic_uint destroyed;
  rumqttc_callback_completion_t *token;
};

static void retry_destroy(void *data) {
  struct retry_owner *owner = data;
  REQUIRE(atomic_fetch_add(&owner->destroyed, 1) == 0);
}

static void retry_decide(void *data, const rumqttc_retry_context_t *request,
                         rumqttc_callback_completion_t *completion) {
  struct retry_owner *owner = data;
  unsigned index = atomic_load(&owner->calls);
  REQUIRE(request->struct_size >= sizeof(*request));
  REQUIRE(request->protocol == owner->protocol);
  REQUIRE(request->phase == RUMQTTC_CONNECTION_PHASE_ATTEMPT);
  REQUIRE(request->cycles_started == index + 1 && request->retries_since_reset == index);
  REQUIRE(request->reset_count == 0 && request->remaining_backoff_ms == 0);
  REQUIRE(request->budget_kind == RUMQTTC_RECONNECT_BUDGET_FINITE);
  REQUIRE(request->retry_limit == 2 && index < 2);
  REQUIRE(request->broker_reason_present);
  REQUIRE(request->broker_reason == (owner->protocol == RUMQTTC_PROTOCOL_V4 ? 3u : 0x89u));
  REQUIRE(request->native_failure.present);
  REQUIRE(request->native_failure.code == RUMQTTC_NATIVE_FAILURE_BROKER_REFUSED);
  REQUIRE(request->error_code.len == strlen("BROKER_REJECTED"));
  REQUIRE(!memcmp(request->error_code.data, "BROKER_REJECTED", request->error_code.len));
  REQUIRE(rumqttc_callback_retry_complete(completion, RUMQTTC_RETRY_STOP, 1) ==
          RUMQTTC_INVALID_ARGUMENT);
  if (index == 1) {
    CHECK(rumqttc_callback_retry_complete(completion, RUMQTTC_RETRY_ALLOW, 0));
    REQUIRE(rumqttc_callback_retry_complete(completion, RUMQTTC_RETRY_STOP, 0) ==
            RUMQTTC_INVALID_STATE);
  } else if (owner->outcome != ABANDON) {
    CHECK(rumqttc_callback_completion_retain(completion, &owner->token));
  }
  atomic_fetch_add(&owner->calls, 1);
}

static void retry_decisions(rumqttc_protocol_t protocol, enum outcome outcome) {
  rumqttc_retry_vtable_t vtable = {sizeof(vtable), retry_decide, retry_destroy, {0, 0}};
  rumqttc_reconnect_options_t options = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_reconnect_diagnostics_t diagnostics = RUMQTTC_RECONNECT_DIAGNOSTICS_INIT;
  rumqttc_config_t *config = NULL;
  rumqttc_client_t *client = NULL;
  struct retry_owner owner = {protocol, outcome, 0, 0, NULL};
  struct retry_owner cleared = {protocol, outcome, 0, 0, NULL};
  uint64_t timeout = outcome == TIMEOUT_REPLY ? 100 : NATIVE_DEADLINE_MS;
  char id[80];
  REQUIRE(snprintf(id, sizeof(id), "native-reconnect-%s-%u-%u",
                   outcome == AUTH ? "auth" : "decision", (unsigned)outcome, (unsigned)protocol) > 0);
  CHECK(rumqttc_config_new(protocol, &config, NULL));
  CHECK(rumqttc_config_set_broker(config, native_string("127.0.0.1"), native_test_port(), NULL));
  CHECK(rumqttc_config_set_client_id(config, native_string(id), NULL));
  /* ERROR_OUT_FAILURE: rumqttc_config_set_retry_decision */
  REQUIRE(rumqttc_config_set_retry_decision(config, &vtable, &owner, timeout, NULL) == RUMQTTC_INVALID_STATE);
  options.initial_delay_ms = options.maximum_delay_ms = 0;
  options.budget_kind = RUMQTTC_RECONNECT_BUDGET_FINITE;
  options.retry_limit = 2;
  CHECK(rumqttc_config_set_reconnect_policy(config, &options, NULL));
  REQUIRE(rumqttc_config_set_retry_decision(config, &vtable, &owner, 0, NULL) == RUMQTTC_INVALID_ARGUMENT);
  REQUIRE(!atomic_load(&owner.destroyed));
  CHECK(rumqttc_config_set_retry_decision(config, &vtable, &cleared, timeout, NULL));
  /* ERROR_OUT_FAILURE: rumqttc_config_clear_retry_decision */
  REQUIRE(rumqttc_config_clear_retry_decision(NULL, NULL) == RUMQTTC_INVALID_ARGUMENT);
  /* ERROR_OUT_SUCCESS: rumqttc_config_clear_retry_decision */
  CHECK(rumqttc_config_clear_retry_decision(config, NULL));
  REQUIRE(atomic_load(&cleared.destroyed) == 1);
  /* ERROR_OUT_SUCCESS: rumqttc_config_set_retry_decision */
  CHECK(rumqttc_config_set_retry_decision(config, &vtable, &owner, timeout, NULL));
  CHECK(rumqttc_client_start(config, &client, NULL));
  rumqttc_config_destroy(config);

  uint64_t began = native_monotonic_ms();
  if (outcome != AUTH) {
    while (!atomic_load(&owner.calls)) {
      REQUIRE(native_monotonic_ms() - began < NATIVE_DEADLINE_MS);
      native_sleep_ms(1);
    }
  }
  if (outcome == CANCEL) {
    CHECK(rumqttc_client_close_now_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  } else {
    if (outcome == EXHAUST || outcome == STOP) {
      CHECK(rumqttc_client_pause_reconnect(client, NULL));
      CHECK(rumqttc_client_request_reconnect_attempt(client, NULL));
      began = native_monotonic_ms();
      if (outcome == EXHAUST) {
        CHECK(rumqttc_callback_retry_complete(owner.token, RUMQTTC_RETRY_DELAY, 50));
        CHECK(rumqttc_client_resume_reconnect(client, NULL));
      } else {
        CHECK(rumqttc_callback_retry_complete(owner.token, RUMQTTC_RETRY_STOP, 0));
      }
      REQUIRE(rumqttc_callback_retry_complete(owner.token, RUMQTTC_RETRY_ALLOW, 0) == RUMQTTC_INVALID_STATE);
    }
    rumqttc_event_t *event = native_wait_event(client, RUMQTTC_EVENT_DRIVER_TERMINATED);
    rumqttc_error_t *error = NULL;
    CHECK(rumqttc_event_disconnected(event, NULL, &error));
    if (outcome == EXHAUST) {
      REQUIRE(native_monotonic_ms() - began >= 49);
      expect_code(error, "RECONNECT_EXHAUSTED");
    } else if (outcome == STOP) {
      expect_code(error, "RETRY_STOPPED");
    } else if (outcome == TIMEOUT_REPLY) {
      expect_code(error, "RETRY_DECISION_TIMEOUT");
    } else if (outcome == ABANDON) {
      expect_code(error, "RETRY_DECISION_ABANDONED");
    }
    rumqttc_error_destroy(error);
    rumqttc_event_destroy(event);
  }
  CHECK(rumqttc_client_reconnect_diagnostics(client, &diagnostics, NULL));
  REQUIRE(diagnostics.cycles_started == (outcome == EXHAUST ? 3u : 1u));
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  REQUIRE(atomic_load(&owner.calls) == (outcome == AUTH ? 0u : outcome == EXHAUST ? 2u : 1u));
  if (owner.token) {
    REQUIRE(!atomic_load(&owner.destroyed));
    REQUIRE(rumqttc_callback_retry_complete(owner.token, RUMQTTC_RETRY_ALLOW, 0) == RUMQTTC_INVALID_STATE);
    rumqttc_callback_completion_destroy(owner.token);
  }
  REQUIRE(atomic_load(&owner.destroyed) == 1);
}

int main(void) {
  for (rumqttc_protocol_t protocol = RUMQTTC_PROTOCOL_V4;
       protocol <= RUMQTTC_PROTOCOL_V5; ++protocol) {
    exhaustion(protocol);
    backoff_close(protocol);
    recovery(protocol);
    authentication(protocol);
    scheduling(protocol);
    for (enum outcome result = STOP; result <= AUTH; ++result)
      retry_decisions(protocol, result);
  }
  return 0;
}
