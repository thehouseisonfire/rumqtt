/* Real C consumer. The external runner samples this process at each barrier. */
#if !defined(_WIN32)
#define _POSIX_C_SOURCE 200809L
#endif
#include "native_common.h"
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#if defined(_WIN32)
#include <windows.h>
#else
#include <time.h>
#endif

static uint64_t clock_ns(void) {
#if defined(_WIN32)
    LARGE_INTEGER value, frequency;
    REQUIRE(QueryPerformanceCounter(&value) && QueryPerformanceFrequency(&frequency));
    uint64_t ticks = (uint64_t)value.QuadPart;
    uint64_t ticks_per_second = (uint64_t)frequency.QuadPart;
    return ticks / ticks_per_second * UINT64_C(1000000000) +
           ticks % ticks_per_second * UINT64_C(1000000000) / ticks_per_second;
#else
    struct timespec value;
    REQUIRE(clock_gettime(CLOCK_MONOTONIC, &value) == 0);
    return (uint64_t)value.tv_sec * UINT64_C(1000000000) + (uint64_t)value.tv_nsec;
#endif
}

static void barrier(void) {
    int input;
    fflush(stdout);
    input = getchar();
    REQUIRE(input == '\n');
}

static void json_string(rumqttc_string_view_t text) {
    putchar('"');
    for (size_t i = 0; i < text.len; ++i) {
        unsigned char byte = (unsigned char)text.data[i];
        if (byte == '"' || byte == '\\')
            putchar('\\');
        if (byte < 32)
            printf("\\u%04x", byte);
        else
            putchar(byte);
    }
    putchar('"');
}

static void samples(const char *name, const uint64_t *values, size_t count, size_t stride) {
    printf("\"%s\":[", name);
    for (size_t i = 0; i < count; i += stride)
        printf("%s%llu", i ? "," : "", (unsigned long long)values[i]);
    printf("]");
}

typedef struct busy_producer {
    rumqttc_client_t *client;
    atomic_int stop;
    size_t admitted;
} busy_producer;

static int produce(void *argument) {
    busy_producer *producer = argument;
    rumqttc_publish_options_t options = native_publish_options(RUMQTTC_QOS_0);
    unsigned char payload[64] = {0};
    while (!atomic_load(&producer->stop)) {
        rumqttc_completion_t *pending[8] = {NULL};
        size_t admitted = 0;
        /* Bound offered work like the eight public asyncio producers. A continuous
         * untracked producer otherwise measures queue saturation, not peer scheduling. */
        for (size_t i = 0; i < 8 && !atomic_load(&producer->stop); ++i) {
            rumqttc_status_t status = rumqttc_client_publish_tracked(producer->client, native_string("execution/busy"),
                                                                     native_bytes(payload, sizeof(payload)), &options,
                                                                     &pending[admitted], NULL);
            if (status == RUMQTTC_BACKPRESSURE)
                break;
            CHECK(status);
            admitted++;
            producer->admitted++;
        }
        for (size_t i = 0; i < admitted; ++i) {
            CHECK(rumqttc_completion_wait_timeout_ms(pending[i], 5000, NULL));
            rumqttc_completion_destroy(pending[i]);
        }
        if (!admitted)
            native_sleep_ms(0);
    }
    return 0;
}

enum { PEER_BASELINE, PEER_BURST, PEER_STOP, PEER_SAMPLE_LIMIT = 16384 };

typedef struct {
    rumqttc_client_t *client;
    atomic_int phase;
    atomic_size_t completed;
    uint64_t *latencies[2];
    uint64_t *burst_started;
    size_t counts[2];
} peer_probe;

static int probe_peer(void *argument) {
    peer_probe *probe = argument;
    rumqttc_publish_options_t options = native_publish_options(RUMQTTC_QOS_1);
    unsigned char payload[64] = {0};
    int phase;
    while ((phase = atomic_load(&probe->phase)) != PEER_STOP) {
        rumqttc_completion_t *completion = NULL;
        uint64_t started = clock_ns();
        CHECK(rumqttc_client_publish_tracked(probe->client, native_string("execution/peer"),
                                             native_bytes(payload, sizeof(payload)), &options, &completion, NULL));
        native_wait_completion(completion, RUMQTTC_COMPLETION_QOS1_ACKNOWLEDGED);
        uint64_t latency = clock_ns() - started;
        size_t sample = probe->counts[phase];
        REQUIRE(sample < PEER_SAMPLE_LIMIT);
        probe->latencies[phase][sample] = latency;
        if (phase == PEER_BURST)
            probe->burst_started[sample] = started;
        ++probe->counts[phase];
        rumqttc_completion_destroy(completion);
        atomic_fetch_add(&probe->completed, 1);
        native_sleep_ms(1);
    }
    return 0;
}

static void wait_for_peer_progress(peer_probe *probe) {
    /* With one request in flight, two new completions include a publish started after this observation. */
    size_t required = atomic_load(&probe->completed) + 2;
    uint64_t deadline = native_monotonic_ms() + NATIVE_DEADLINE_MS;
    while (atomic_load(&probe->completed) < required) {
        REQUIRE(native_monotonic_ms() < deadline);
        native_sleep_ms(1);
    }
}

static rumqttc_status_t start_peer(rumqttc_protocol_t protocol, rumqttc_execution_context_t *context,
                                   rumqttc_client_t **client, rumqttc_error_t **error) {
    const char *host = getenv("RUMQTTC_EXECUTION_LISTEN_ADDRESS");
    const char *port_text = getenv("RUMQTTC_EXECUTION_PEER_PORT");
    char *end = NULL;
    REQUIRE(host != NULL && port_text != NULL);
    unsigned long port = strtoul(port_text, &end, 10);
    REQUIRE(end != port_text && *end == '\0' && port > 0 && port <= UINT16_MAX);

    rumqttc_config_t *config = NULL;
    CHECK(rumqttc_config_new(protocol, &config, NULL));
    CHECK(rumqttc_config_set_broker(config, native_string(host), (uint16_t)port, NULL));
    CHECK(rumqttc_config_set_client_id(config, native_string("execution-healthy-peer"), NULL));
    CHECK(rumqttc_config_set_emit_outgoing_events(config, 0, NULL));
    if (context)
        CHECK(rumqttc_config_set_execution_context(config, context, NULL));
    rumqttc_status_t status = rumqttc_client_start(config, client, error);
    rumqttc_config_destroy(config);
    return status;
}

static void wait_for_reconnected_clients(rumqttc_client_t **clients, size_t count, uint64_t timeout_ms) {
    uint64_t deadline = native_monotonic_ms() + timeout_ms;
    for (size_t i = 0; i < count; ++i) {
        rumqttc_event_kind_t kind;
        int disconnected = 0;
        do {
            uint64_t now = native_monotonic_ms();
            rumqttc_event_t *event = NULL;
            REQUIRE(now < deadline);
            CHECK(rumqttc_client_event_recv_timeout_ms(clients[i], deadline - now, &event, NULL));
            CHECK(rumqttc_event_kind(event, &kind));
            rumqttc_event_destroy(event);
            REQUIRE(kind != RUMQTTC_EVENT_DRIVER_TERMINATED);
            if (kind == RUMQTTC_EVENT_DISCONNECTED)
                disconnected = 1;
        } while (kind != RUMQTTC_EVENT_CONNECTED || !disconnected);
    }
}

static uint64_t reconnect_with_peer(rumqttc_client_t **clients, size_t count, peer_probe *probe) {
    native_thread_t *thread = native_thread_start(probe_peer, probe);
    REQUIRE(thread != NULL);
    wait_for_peer_progress(probe);
    puts("{\"phase\":\"peer_active\"}");
    barrier();

    atomic_store(&probe->phase, PEER_BURST);
    uint64_t started = clock_ns();
    puts("{\"phase\":\"burst_armed\"}");
    barrier();
    /* The runner keeps the burst broker offline until this progress check succeeds. */
    wait_for_peer_progress(probe);
    puts("{\"phase\":\"peer_progress\"}");
    fflush(stdout);
    wait_for_reconnected_clients(clients, count, 15000);
    uint64_t elapsed = clock_ns() - started;
    puts("{\"phase\":\"reconnected\"}");
    atomic_store(&probe->phase, PEER_STOP);
    barrier();
    REQUIRE(native_thread_join(thread) == 0);
    return elapsed;
}

int main(int argc, char **argv) {
    const char *mode;
    const char *scenario;
    size_t count, rounds, sample_count;
    uint32_t protocol, qos;
    rumqttc_client_t **clients;
    rumqttc_completion_t **operations;
    rumqttc_execution_context_t *contexts[2] = {NULL, NULL};
    size_t context_count;
    size_t started_clients = 0;
    rumqttc_status_t start_status = RUMQTTC_OK;
    rumqttc_error_t *start_error = NULL;
    rumqttc_execution_options_t execution = RUMQTTC_EXECUTION_OPTIONS_INIT;
    uint64_t *started, *admission, *completion, *events;
    uint64_t startup, elapsed, teardown;
    busy_producer producer = {NULL, 0, 0};
    peer_probe peer = {0};
    native_thread_t *producer_thread = NULL;
    unsigned char payload[64] = {0};
    unsigned char *ca = NULL;
    size_t ca_size = 0;
    const char *transport = getenv("RUMQTTC_EXECUTION_TRANSPORT");
    const char *host = getenv("RUMQTTC_EXECUTION_HOST");
    if (host == NULL)
        host = "127.0.0.1";
    REQUIRE(argc == 6);
    mode = argv[1];
    count = (size_t)strtoul(argv[2], NULL, 10);
    protocol = (uint32_t)strtoul(argv[3], NULL, 10);
    qos = (uint32_t)strtoul(argv[4], NULL, 10);
    scenario = argv[5];
    int reconnect_peer = strcmp(scenario, "reconnect-peer") == 0;
    rounds = getenv("RUMQTTC_EXECUTION_ROUNDS") ? (size_t)strtoul(getenv("RUMQTTC_EXECUTION_ROUNDS"), NULL, 10) : 10;
    REQUIRE(count > 0 && count <= 1000 && rounds > 0 && rounds <= 1000 && qos <= 2);
    uint16_t port = native_test_port();
    sample_count = count * rounds;
    clients = calloc(count, sizeof(*clients));
    operations = calloc(count, sizeof(*operations));
    started = calloc(sample_count, sizeof(*started));
    admission = calloc(sample_count, sizeof(*admission));
    completion = calloc(sample_count, sizeof(*completion));
    events = calloc(sample_count, sizeof(*events));
    REQUIRE(clients && operations && started && admission && completion && events);
    execution.client_capacity = count + (size_t)reconnect_peer;
    if (getenv("RUMQTTC_EXECUTION_CA")) {
        FILE *file = fopen(getenv("RUMQTTC_EXECUTION_CA"), "rb");
        long length;
        REQUIRE(file != NULL && fseek(file, 0, SEEK_END) == 0);
        length = ftell(file);
        REQUIRE(length > 0 && length < 65536 && fseek(file, 0, SEEK_SET) == 0);
        ca_size = (size_t)length;
        ca = malloc(ca_size);
        REQUIRE(ca && fread(ca, 1, ca_size, file) == ca_size);
        REQUIRE(fclose(file) == 0);
    }
    context_count = strcmp(mode, "dedicated") == 0 ? 0 : strcmp(mode, "shards") == 0 ? 2 : 1;
    for (size_t i = 0; i < context_count; ++i)
        CHECK(rumqttc_execution_context_new(&execution, &contexts[i], NULL));
    startup = clock_ns();
    for (; started_clients < count; ++started_clients) {
        size_t i = started_clients;
        rumqttc_config_t *config = NULL;
        char identifier[64];
        snprintf(identifier, sizeof(identifier), "execution-%u-%zu", protocol, i);
        CHECK(rumqttc_config_new(protocol, &config, NULL));
        CHECK(rumqttc_config_set_broker(config, native_string(host), port, NULL));
        CHECK(rumqttc_config_set_client_id(config, native_string(identifier), NULL));
        CHECK(rumqttc_config_set_event_capacity(config, 1024, NULL));
        if (reconnect_peer) {
            rumqttc_reconnect_options_t retry = RUMQTTC_RECONNECT_OPTIONS_INIT;
            retry.initial_delay_ms = 20;
            retry.maximum_delay_ms = 20;
            retry.jitter = RUMQTTC_RECONNECT_JITTER_NONE;
            CHECK(rumqttc_config_set_reconnect_policy(config, &retry, NULL));
        }
        if (transport && strcmp(transport, "tls") == 0) {
            CHECK(rumqttc_config_set_transport_tls(config, native_bytes(ca, ca_size), native_bytes(NULL, 0),
                                                   native_bytes(NULL, 0), NULL));
        } else if (transport && (strcmp(transport, "ws") == 0 || strcmp(transport, "wss") == 0)) {
            char url[320];
            int ipv6 = strchr(host, ':') != NULL;
            int length = snprintf(url, sizeof(url), "%s://%s%s%s:%u/mqtt", transport, ipv6 ? "[" : "", host,
                                  ipv6 ? "]" : "", (unsigned)port);
            REQUIRE(length > 0 && (size_t)length < sizeof(url));
            if (strcmp(transport, "wss") == 0)
                CHECK(rumqttc_config_set_transport_wss(config, native_string(url), native_bytes(ca, ca_size),
                                                       native_bytes(NULL, 0), native_bytes(NULL, 0), NULL));
            else
                CHECK(rumqttc_config_set_transport_websocket(config, native_string(url), NULL));
        }
        if (context_count)
            CHECK(rumqttc_config_set_execution_context(config, contexts[i % context_count], NULL));
        start_status = rumqttc_client_start(config, &clients[i], &start_error);
        rumqttc_config_destroy(config);
        if (start_status != RUMQTTC_OK)
            goto cleanup;
        rumqttc_event_destroy(native_wait_event(clients[i], RUMQTTC_EVENT_CONNECTED));
        if (strcmp(scenario, "incoming") == 0) {
            rumqttc_subscription_t subscription = native_subscription("execution/traffic", RUMQTTC_QOS_0);
            CHECK(rumqttc_client_subscribe_tracked(clients[i], &subscription, 1, NULL, &operations[i], NULL));
            CHECK(rumqttc_completion_wait_timeout_ms(operations[i], 5000, NULL));
            rumqttc_completion_destroy(operations[i]);
            operations[i] = NULL;
        }
    }
    startup = clock_ns() - startup;
    if (reconnect_peer) {
        REQUIRE(qos == RUMQTTC_QOS_1 && (!transport || strcmp(transport, "tcp") == 0));
        start_status = start_peer(protocol, contexts[0], &peer.client, &start_error);
        if (start_status != RUMQTTC_OK)
            goto cleanup;
        rumqttc_event_destroy(native_wait_event(peer.client, RUMQTTC_EVENT_CONNECTED));
        atomic_init(&peer.phase, PEER_BASELINE);
        atomic_init(&peer.completed, 0);
        for (size_t i = 0; i < 2; ++i) {
            peer.latencies[i] = calloc(PEER_SAMPLE_LIMIT, sizeof(*peer.latencies[i]));
            REQUIRE(peer.latencies[i] != NULL);
        }
        peer.burst_started = calloc(PEER_SAMPLE_LIMIT, sizeof(*peer.burst_started));
        REQUIRE(peer.burst_started != NULL);
    }
    printf("{\"phase\":\"ready\",\"startup_ns\":%llu}\n", (unsigned long long)startup);
    barrier();
    if (strcmp(scenario, "hotspot") == 0) {
        producer.client = clients[0];
        producer_thread = native_thread_start(produce, &producer);
        REQUIRE(producer_thread != NULL);
    }
    elapsed = clock_ns();
    if (reconnect_peer) {
        elapsed = reconnect_with_peer(clients, count, &peer);
        sample_count = 0;
    } else if (strcmp(scenario, "reconnect") == 0) {
        /* A large group can need several connect attempts while the broker catches up. */
        wait_for_reconnected_clients(clients, count, 30000);
        sample_count = 0;
    } else if (strcmp(scenario, "idle") == 0) {
        native_sleep_ms(200);
        sample_count = 0;
    } else {
        rumqttc_publish_options_t options = native_publish_options(qos);
        for (size_t round = 0; round < rounds; ++round) {
            if (strcmp(scenario, "periodic") == 0)
                native_sleep_ms(100);
            /* Incoming broadcasts use one publisher and all subscribers, avoiding N-squared traffic. */
            size_t publishers = strcmp(scenario, "incoming") == 0 ? 1 : count;
            for (size_t i = 0; i < publishers; ++i) {
                size_t sample = round * count + i;
                started[sample] = clock_ns();
                for (;;) {
                    rumqttc_status_t status = rumqttc_client_publish_tracked(
                        clients[i], native_string("execution/traffic"), native_bytes(payload, sizeof(payload)),
                        &options, &operations[i], NULL);
                    if (status != RUMQTTC_BACKPRESSURE) {
                        CHECK(status);
                        break;
                    }
                    REQUIRE(clock_ns() - started[sample] < UINT64_C(5000000000));
                    native_sleep_ms(0);
                }
                admission[sample] = clock_ns() - started[sample];
            }
            for (size_t i = 0; i < publishers; ++i) {
                CHECK(rumqttc_completion_wait_timeout_ms(operations[i], 5000, NULL));
                completion[round * count + i] = clock_ns() - started[round * count + i];
                rumqttc_completion_destroy(operations[i]);
                operations[i] = NULL;
            }
            if (strcmp(scenario, "incoming") == 0) {
                for (size_t i = 0; i < count; ++i) {
                    rumqttc_event_destroy(native_wait_event(clients[i], RUMQTTC_EVENT_INCOMING_PUBLISH));
                    events[round * count + i] = clock_ns() - started[round * count];
                }
            }
        }
    }
    if (!reconnect_peer)
        elapsed = clock_ns() - elapsed;
    if (producer_thread) {
        atomic_store(&producer.stop, 1);
        REQUIRE(native_thread_join(producer_thread) == 0);
    }
    teardown = clock_ns();
    for (size_t k = 0; k < context_count; ++k)
        CHECK(rumqttc_execution_context_request_shutdown(contexts[k], NULL));
    for (size_t i = 0; i < count; ++i)
        CHECK(rumqttc_client_destroy_timeout_ms(clients[i], 30000, NULL));
    if (peer.client)
        CHECK(rumqttc_client_destroy_timeout_ms(peer.client, 30000, NULL));
    for (size_t k = 0; k < context_count; ++k) {
        CHECK(rumqttc_execution_context_join_timeout_ms(contexts[k], 30000, NULL));
        rumqttc_execution_context_release(contexts[k]);
    }
    teardown = clock_ns() - teardown;
    printf("{\"phase\":\"finished\",\"elapsed_ns\":%llu,\"teardown_ns\":%llu,", (unsigned long long)elapsed,
           (unsigned long long)teardown);
    printf("\"busy_admitted\":%zu,", producer.admitted);
    samples("admission_ns", admission, sample_count, strcmp(scenario, "incoming") == 0 ? count : 1);
    printf(",");
    samples("completion_ns", completion, sample_count, strcmp(scenario, "incoming") == 0 ? count : 1);
    printf(",");
    samples("event_ns", events, strcmp(scenario, "incoming") == 0 ? sample_count : 0, 1);
    if (reconnect_peer) {
        printf(",");
        samples("peer_baseline_ns", peer.latencies[PEER_BASELINE], peer.counts[PEER_BASELINE], 1);
        printf(",");
        samples("peer_burst_ns", peer.latencies[PEER_BURST], peer.counts[PEER_BURST], 1);
        printf(",");
        samples("peer_burst_started_ns", peer.burst_started, peer.counts[PEER_BURST], 1);
        free(peer.latencies[PEER_BASELINE]);
        free(peer.latencies[PEER_BURST]);
        free(peer.burst_started);
    }
    printf("}\n");
    barrier();

cleanup:
    if (start_status != RUMQTTC_OK) {
        rumqttc_string_view_t message = {NULL, 0};
        if (start_error)
            CHECK(rumqttc_error_message(start_error, &message));
        printf("{\"phase\":\"failed_start\",\"status\":%u,\"started_clients\":%zu,\"error\":", start_status,
               started_clients);
        json_string(message);
        printf("}\n");
        rumqttc_error_destroy(start_error);
        fflush(stdout);
        for (size_t i = 0; i < started_clients; ++i)
            CHECK(rumqttc_client_destroy_timeout_ms(clients[i], 5000, NULL));
        for (size_t k = 0; k < context_count; ++k) {
            CHECK(rumqttc_execution_context_request_shutdown(contexts[k], NULL));
            CHECK(rumqttc_execution_context_join_timeout_ms(contexts[k], 30000, NULL));
            rumqttc_execution_context_release(contexts[k]);
        }
    }
    free(clients);
    free(operations);
    free(started);
    free(admission);
    free(completion);
    free(events);
    free(ca);
    return start_status == RUMQTTC_OK ? 0 : 2;
}
