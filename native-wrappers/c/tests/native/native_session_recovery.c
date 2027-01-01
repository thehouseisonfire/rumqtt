#include "native_common.h"

void native_test_session_recovery(void);

static void load_empty(void *data, const rumqttc_store_request_t *request,
                       rumqttc_callback_completion_t *completion) {
  (void)data;
  REQUIRE(request->operation == RUMQTTC_STORE_LOAD);
  CHECK(rumqttc_callback_store_load_complete(completion, RUMQTTC_STORE_NOT_FOUND, native_bytes(NULL, 0)));
}

static void fail_clear(void *data, const rumqttc_store_request_t *request,
                       rumqttc_callback_completion_t *completion) {
  (void)data;
  REQUIRE(request->operation == RUMQTTC_STORE_CLEAR);
  CHECK(rumqttc_callback_store_write_complete(completion, RUMQTTC_STORE_FAILED));
}

static void save_success(void *data, const rumqttc_store_request_t *request,
                         rumqttc_callback_completion_t *completion) {
  (void)data;
  REQUIRE(request->operation == RUMQTTC_STORE_SAVE);
  CHECK(rumqttc_callback_store_write_complete(completion, RUMQTTC_STORE_FOUND));
}

static void destroy_owner(void *data) { (void)data; }

static void start_auth(void *data, const rumqttc_auth_request_t *request,
                       rumqttc_callback_completion_t *completion) {
  rumqttc_auth_response_t response = RUMQTTC_AUTH_RESPONSE_INIT;
  (void)data;
  REQUIRE(request->exchange == RUMQTTC_AUTH_EXCHANGE_INITIAL);
  REQUIRE(request->stage == RUMQTTC_AUTH_REQUEST_START);
  response.action = RUMQTTC_AUTH_ACTION_SEND;
  response.method_present = 1;
  response.method = native_string("custom");
  CHECK(rumqttc_callback_auth_complete(completion, &response));
}

static void clear_failure(rumqttc_protocol_t protocol) {
  rumqttc_store_vtable_t table = RUMQTTC_STORE_VTABLE_INIT;
  rumqttc_store_registration_t *registration = NULL;
  rumqttc_config_t *config = NULL;
  rumqttc_client_t *client = NULL;
  rumqttc_completion_t *completion = NULL;
  rumqttc_completion_t *discarded = NULL;
  rumqttc_completion_t *rejected = NULL;
  rumqttc_error_t *error = NULL;
  rumqttc_reconnect_options_t retry = RUMQTTC_RECONNECT_OPTIONS_INIT;
  rumqttc_session_recovery_snapshot_t progress = RUMQTTC_SESSION_RECOVERY_SNAPSHOT_INIT;
  rumqttc_event_t *event;
  uint8_t present;
  uint32_t failure;
  table.load = load_empty;
  table.save = save_success;
  table.clear = fail_clear;
  table.destroy = destroy_owner;
  retry.initial_delay_ms = retry.maximum_delay_ms = 1000;
  CHECK(rumqttc_store_registration_new(&table, NULL, &registration, NULL));
  CHECK(rumqttc_config_new(protocol, &config, NULL));
  CHECK(rumqttc_config_set_broker(config, native_string("127.0.0.1"), native_test_port(), NULL));
  CHECK(rumqttc_config_set_client_id(config, native_string(protocol == RUMQTTC_PROTOCOL_V4
        ? "native-session-recovery-clear-v4" : "native-session-recovery-clear-v5"), NULL));
  if (protocol == RUMQTTC_PROTOCOL_V4) {
    CHECK(rumqttc_config_set_v4_clean_session(config, 0, NULL));
  } else {
    rumqttc_auth_vtable_t auth = RUMQTTC_AUTH_VTABLE_INIT;
    rumqttc_auth_registration_t *owner = NULL;
    auth.respond = start_auth;
    auth.destroy = destroy_owner;
    CHECK(rumqttc_auth_registration_new(&auth, NULL, &owner, NULL));
    CHECK(rumqttc_config_set_v5_authenticator(config, owner, native_string("custom"), NATIVE_DEADLINE_MS, NULL));
    rumqttc_auth_registration_destroy(owner);
    CHECK(rumqttc_config_set_v5_session(config, 0, 1, 60, NULL));
  }
  CHECK(rumqttc_config_set_session_store(config, registration, native_string("recovery"),
                                       NATIVE_DEADLINE_MS, 1024 * 1024, NULL));
  CHECK(rumqttc_config_set_reconnect_policy(config, &retry, NULL));
  CHECK(rumqttc_client_start(config, &client, NULL));
  CHECK(rumqttc_client_pause_reconnect(client, NULL));
  rumqttc_config_destroy(config);
  rumqttc_store_registration_destroy(registration);
  event = native_wait_event(client, RUMQTTC_EVENT_DISCONNECTED);
  rumqttc_event_destroy(event);
  if (protocol == RUMQTTC_PROTOCOL_V4) {
    rumqttc_publish_options_t options = native_publish_options(RUMQTTC_QOS_1);
    CHECK(rumqttc_client_publish_tracked(client, native_string("old"), native_bytes(NULL, 0),
                                        &options, &discarded, NULL));
  } else {
    CHECK(rumqttc_client_reauthenticate_tracked(client, &discarded, NULL));
  }
  CHECK(rumqttc_client_recover_session_tracked(client, &completion, NULL));
  REQUIRE(rumqttc_completion_wait_timeout_ms(completion, NATIVE_DEADLINE_MS, &error) != RUMQTTC_OK);
  CHECK(rumqttc_error_session_recovery_failure(error, &present, &failure));
  REQUIRE(present && failure == RUMQTTC_RECOVERY_FAILURE_PERSISTENCE);
  CHECK(rumqttc_error_store_failure(error, &present, &failure));
  REQUIRE(present && failure == RUMQTTC_STORE_FAILURE_CLEAR);
  CHECK(rumqttc_completion_session_recovery_snapshot(completion, &progress, NULL));
  REQUIRE(progress.phase == RUMQTTC_RECOVERY_PHASE_FAILED);
  REQUIRE(progress.failure_phase == RUMQTTC_RECOVERY_PHASE_CLEARING_CHECKPOINT);
  REQUIRE(progress.abandonment_committed && !progress.checkpoint_cleared && !progress.fresh_established);
  REQUIRE(rumqttc_client_recover_session_tracked(client, &rejected, NULL) != RUMQTTC_OK);
  REQUIRE(rejected == NULL);
  CHECK(rumqttc_client_destroy_timeout_ms(client, NATIVE_DEADLINE_MS, NULL));
  CHECK(rumqttc_completion_session_recovery_snapshot(completion, &progress, NULL));
  REQUIRE(progress.phase == RUMQTTC_RECOVERY_PHASE_FAILED && progress.abandonment_committed);
  rumqttc_error_destroy(error);
  rumqttc_completion_destroy(completion);

  /* The discarded operation retains its own outcome even after terminal store failure. */
  error = NULL;
  REQUIRE(rumqttc_completion_wait_timeout_ms(discarded, NATIVE_DEADLINE_MS, &error) != RUMQTTC_OK);
  CHECK(rumqttc_error_store_failure(error, &present, &failure));
  REQUIRE(!present);
  if (protocol == RUMQTTC_PROTOCOL_V4) {
    CHECK(rumqttc_error_publish_failure(error, &present, &failure));
    REQUIRE(present && failure == RUMQTTC_PUBLISH_FAILURE_SESSION_RESET);
  } else {
    CHECK(rumqttc_error_auth_failure(error, &present, &failure));
    REQUIRE(present && failure == RUMQTTC_AUTH_FAILURE_SESSION_RESET);
  }
  rumqttc_error_destroy(error);
  rumqttc_completion_destroy(discarded);
}

int main(void) {
  native_test_session_recovery();
  clear_failure(RUMQTTC_PROTOCOL_V4);
  clear_failure(RUMQTTC_PROTOCOL_V5);
  return 0;
}
