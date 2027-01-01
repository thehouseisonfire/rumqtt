#ifndef MQTTBYTES_H
#define MQTTBYTES_H

/* Generated from mqttbytes-c-next. See README.md for the ownership and ABI contract. */

#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

#define MQTTBYTES_ABI_VERSION 1

#define MQTTBYTES_CAP_V4 1

#define MQTTBYTES_CAP_V5 2

#define MQTTBYTES_CAP_VISIT 4

#define MQTTBYTES_MAX_ITEMS 65535

#define MQTTBYTES_OK 0

#define MQTTBYTES_INVALID_ARGUMENT 1

#define MQTTBYTES_INCOMPLETE 2

#define MQTTBYTES_MALFORMED 3

#define MQTTBYTES_SIZE_LIMIT 4

#define MQTTBYTES_ITEM_LIMIT 5

#define MQTTBYTES_NO_SPACE 6

#define MQTTBYTES_INVALID_UTF8 7

#define MQTTBYTES_INVALID_PROPERTY 8

#define MQTTBYTES_INVALID_REASON 9

#define MQTTBYTES_INVALID_QOS 10

#define MQTTBYTES_INVALID_PACKET_ID 11

#define MQTTBYTES_INVALID_LENGTH 12

#define MQTTBYTES_INVALID_VERSION 13

#define MQTTBYTES_CONNECT 1

#define MQTTBYTES_CONNACK 2

#define MQTTBYTES_PUBLISH 3

#define MQTTBYTES_PUBACK 4

#define MQTTBYTES_PUBREC 5

#define MQTTBYTES_PUBREL 6

#define MQTTBYTES_PUBCOMP 7

#define MQTTBYTES_SUBSCRIBE 8

#define MQTTBYTES_SUBACK 9

#define MQTTBYTES_UNSUBSCRIBE 10

#define MQTTBYTES_UNSUBACK 11

#define MQTTBYTES_PINGREQ 12

#define MQTTBYTES_PINGRESP 13

#define MQTTBYTES_DISCONNECT 14

#define MQTTBYTES_AUTH 15

#define MQTTBYTES_PAYLOAD_FORMAT_INDICATOR 1

#define MQTTBYTES_MESSAGE_EXPIRY_INTERVAL 2

#define MQTTBYTES_CONTENT_TYPE 3

#define MQTTBYTES_RESPONSE_TOPIC 8

#define MQTTBYTES_CORRELATION_DATA 9

#define MQTTBYTES_SUBSCRIPTION_IDENTIFIER 11

#define MQTTBYTES_SESSION_EXPIRY_INTERVAL 17

#define MQTTBYTES_ASSIGNED_CLIENT_IDENTIFIER 18

#define MQTTBYTES_SERVER_KEEP_ALIVE 19

#define MQTTBYTES_AUTHENTICATION_METHOD 21

#define MQTTBYTES_AUTHENTICATION_DATA 22

#define MQTTBYTES_REQUEST_PROBLEM_INFORMATION 23

#define MQTTBYTES_WILL_DELAY_INTERVAL 24

#define MQTTBYTES_REQUEST_RESPONSE_INFORMATION 25

#define MQTTBYTES_RESPONSE_INFORMATION 26

#define MQTTBYTES_SERVER_REFERENCE 28

#define MQTTBYTES_REASON_STRING 31

#define MQTTBYTES_RECEIVE_MAXIMUM 33

#define MQTTBYTES_TOPIC_ALIAS_MAXIMUM 34

#define MQTTBYTES_TOPIC_ALIAS 35

#define MQTTBYTES_MAXIMUM_QOS 36

#define MQTTBYTES_RETAIN_AVAILABLE 37

#define MQTTBYTES_USER_PROPERTY 38

#define MQTTBYTES_MAXIMUM_PACKET_SIZE 39

#define MQTTBYTES_WILDCARD_SUBSCRIPTION_AVAILABLE 40

#define MQTTBYTES_SUBSCRIPTION_IDENTIFIERS_AVAILABLE 41

#define MQTTBYTES_SHARED_SUBSCRIPTION_AVAILABLE 42

typedef struct MqttPacket MqttPacket;

/**
 * On success size is the first frame length. INCOMPLETE reports additional
 * input needed, `NO_SPACE` and `SIZE_LIMIT` report total required bytes.
 */
typedef struct MqttResult {
  uint32_t status;
  size_t size;
} MqttResult;

/**
 * Byte strings are length-delimited. NULL requires len = 0.
 */
typedef struct MqttBytes {
  const uint8_t *data;
  size_t len;
} MqttBytes;

/**
 * Use number for numeric properties, value for binary/text, and both
 * key and value for User Property. Zero unused fields.
 */
typedef struct MqttProperty {
  uint8_t id;
  uint32_t number;
  struct MqttBytes key;
  struct MqttBytes value;
} MqttProperty;

/**
 * Only path applies to UNSUBSCRIBE. MQTT 3.1.1 SUBSCRIBE uses path and qos.
 */
typedef struct MqttFilter {
  struct MqttBytes path;
  uint8_t qos;
  uint8_t no_local;
  uint8_t retain_as_published;
  uint8_t retain_handling;
} MqttFilter;

/**
 * Zero-initialize before building. Use MQTT protocol level 4 or 5, packet
 * type 1..15 and raw reason codes. Flags are 0 or 1.
 *
 * A non-NULL username, password or `will_topic` marks presence even at
 * length zero. Zero `packet_id` means absent for `QoS` 0. Arrays preserve wire order.
 */
typedef struct MqttFields {
  uint8_t version;
  uint8_t kind;
  uint16_t packet_id;
  uint8_t reason;
  uint8_t session_present;
  uint8_t clean_start;
  uint16_t keep_alive;
  struct MqttBytes client_id;
  struct MqttBytes username;
  struct MqttBytes password;
  struct MqttBytes will_topic;
  struct MqttBytes will_payload;
  uint8_t will_qos;
  uint8_t will_retain;
  const struct MqttProperty *will_properties;
  size_t will_property_count;
  uint8_t dup;
  uint8_t qos;
  uint8_t retain;
  struct MqttBytes topic;
  struct MqttBytes payload;
  const struct MqttProperty *properties;
  size_t property_count;
  const struct MqttFilter *filters;
  size_t filter_count;
  struct MqttBytes reasons;
} MqttFields;

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

uint32_t mqttbytes_abi_version(void);

uint32_t mqttbytes_capabilities(void);

/**
 * Check framing only. `max_size` includes the fixed header, 0 permits the MQTT maximum.
 *
 * # Safety
 * Input must be readable for its length during the call.
 */
struct MqttResult mqttbytes_inspect(uint8_t version, struct MqttBytes input, size_t max_size);

/**
 * Validate a frame and optionally visit its fields without copying the payload.
 *
 * # Safety
 * Keep input readable and immutable through return. The synchronous callback
 * must not unwind, retain any views, or modify the input or fields.
 */
struct MqttResult mqttbytes_visit(uint8_t version,
                                  struct MqttBytes input,
                                  size_t max_size,
                                  void (*visit)(const struct MqttFields*, void*),
                                  void *context);

/**
 * Copy and decode the first frame. On failure *out is NULL.
 *
 * # Safety
 * Input must be readable during the call. Supply a separate writable out slot.
 */
struct MqttResult mqttbytes_decode(uint8_t version,
                                   struct MqttBytes input,
                                   size_t max_size,
                                   struct MqttPacket **out);

/**
 * Validate and build an owned packet. On failure *out is NULL.
 *
 * # Safety
 * Supply readable initialized fields and arrays and a separate writable out slot.
 */
struct MqttResult mqttbytes_packet_new(const struct MqttFields *fields, struct MqttPacket **out);

/**
 * Replace all fields atomically. A failed update preserves existing views.
 *
 * # Safety
 * Use an exclusive live handle. Input may refer to its current fields.
 * Successful replacement invalidates all previously returned views.
 */
struct MqttResult mqttbytes_packet_set(struct MqttPacket *packet, const struct MqttFields *fields);

/**
 * Get a shallow field snapshot and/or the original validated wire bytes.
 *
 * # Safety
 * Use a live handle and separate writable output slots (either may be NULL).
 * Pointers remain read-only and valid until successful replacement or free.
 */
struct MqttResult mqttbytes_packet_get(const struct MqttPacket *packet,
                                       struct MqttFields *fields,
                                       struct MqttBytes *wire);

/**
 * # Safety
 * Pass NULL or a uniquely owned live handle once. All views expire.
 */
void mqttbytes_packet_free(struct MqttPacket *packet);

/**
 * Validate and measure the canonical encoding.
 *
 * # Safety
 * Supply readable initialized fields and arrays for the duration of the call.
 */
struct MqttResult mqttbytes_encoded_len(const struct MqttFields *fields);

/**
 * Encode directly into the output prefix. Validation or capacity errors leave it unchanged.
 *
 * # Safety
 * Supply readable initialized fields and arrays. Output must be initialized,
 * exclusively writable for capacity bytes, and disjoint from all inputs.
 */
struct MqttResult mqttbytes_encode(const struct MqttFields *fields,
                                   uint8_t *output,
                                   size_t capacity);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* MQTTBYTES_H */
