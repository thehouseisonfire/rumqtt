#include <stdio.h>
#include <string.h>
#include "mqttbytes.h"

int main(void) {
    const uint8_t topic[] = "room/temperature";
    const uint8_t payload[] = {0, 23, 0xff};
    MqttFields publish = {0};
    publish.version = 5;
    publish.kind = MQTTBYTES_PUBLISH;
    publish.topic = (MqttBytes){topic, sizeof(topic) - 1};
    publish.payload = (MqttBytes){payload, sizeof(payload)};

    uint8_t buffer[128] = {0};
    MqttResult encoded = mqttbytes_encode(&publish, buffer, sizeof(buffer));
    if (encoded.status != MQTTBYTES_OK) {
        return 1;
    }

    MqttPacket *packet = NULL;
    MqttBytes input = {buffer, encoded.size};
    MqttResult decoded = mqttbytes_decode(5, input, sizeof(buffer), &packet);
    if (decoded.status != MQTTBYTES_OK) {
        return 1;
    }
    memset(buffer, 0, sizeof(buffer)); /* The packet owns its copy. */
    MqttFields received;
    int ok = mqttbytes_packet_get(packet, &received, NULL).status == MQTTBYTES_OK
        && received.kind == MQTTBYTES_PUBLISH
        && received.payload.len == sizeof(payload)
        && memcmp(received.payload.data, payload, sizeof(payload)) == 0;
    if (ok) {
        printf("%.*s received %zu bytes\n", (int)received.topic.len,
               (const char *)received.topic.data, received.payload.len);
    }
    mqttbytes_packet_free(packet);
    return ok ? 0 : 1;
}
