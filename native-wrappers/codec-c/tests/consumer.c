#ifdef NDEBUG
#undef NDEBUG
#endif
#include <assert.h>
#include <string.h>
#include "mqttbytes.h"

#define TEXT(s) {(const uint8_t *)(s), sizeof(s) - 1}

static void visit_publish(const MqttFields *f, void *context) {
    const uint8_t **expected = context;
    assert(f->payload.data == *expected && f->payload.len == 3);
    assert(f->property_count == 3);
    assert(f->properties[0].id == MQTTBYTES_USER_PROPERTY);
    assert(f->properties[1].id == MQTTBYTES_TOPIC_ALIAS && f->properties[1].number == 7);
    assert(f->properties[2].id == MQTTBYTES_USER_PROPERTY);
    assert(f->properties[2].value.len == 0);
    assert(f->properties[2].key.len == 1 && f->properties[2].key.data[0] == 'a');
    *expected = NULL;
}

static void test_visit(void) {
    const MqttProperty props[] = {
        {MQTTBYTES_USER_PROPERTY, 0, TEXT("a"), TEXT("")},
        {MQTTBYTES_TOPIC_ALIAS, 7, {0}, {0}},
        {MQTTBYTES_USER_PROPERTY, 0, TEXT("a"), TEXT("")}
    };
    MqttFields f = {0};
    f.kind = MQTTBYTES_PUBLISH;
    f.version = 5;
    f.properties = props;
    f.property_count = 3;
    f.payload = (MqttBytes)TEXT("\0\xffz");
    uint8_t buf[128] = {0};
    const MqttResult size = mqttbytes_encoded_len(&f);
    assert(size.status == MQTTBYTES_OK && size.size < sizeof(buf));
    MqttResult result = mqttbytes_encode(&f, NULL, 0);
    assert(result.status == MQTTBYTES_NO_SPACE && result.size == size.size);
    result = mqttbytes_encode(&f, buf, sizeof(buf));
    assert(result.status == MQTTBYTES_OK && result.size == size.size);
    const uint8_t *expected = buf + size.size - 3;
    MqttBytes data = {buf, size.size};
    result = mqttbytes_visit(5, data, 0, visit_publish, &expected);
    assert(result.status == MQTTBYTES_OK && expected == NULL);
    result = mqttbytes_inspect(5, data, data.len - 1);
    assert(result.status == MQTTBYTES_SIZE_LIMIT && result.size == data.len);
    f.version = 4;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_PROPERTY);
}

static void test_builder(void) {
    uint8_t id[] = "client";
    MqttFields f = {0};
    f.version = 5;
    f.kind = MQTTBYTES_CONNECT;
    f.client_id = (MqttBytes){id, sizeof(id) - 1};
    f.password = (MqttBytes)TEXT("");
    MqttPacket *p = NULL;
    assert(mqttbytes_packet_new(&f, &p).status == MQTTBYTES_OK);
    id[0] = 'X';
    MqttBytes wire;
    assert(mqttbytes_packet_get(p, &f, &wire).status == MQTTBYTES_OK);
    assert(f.client_id.data[0] == 'c' && wire.data[0] == 0x10);
    assert(!f.username.data && f.password.data && !f.password.len);
    f.version = 4;
    assert(mqttbytes_packet_set(p, &f).status == MQTTBYTES_INVALID_ARGUMENT);
    assert(f.client_id.data[0] == 'c');
    f.username = (MqttBytes)TEXT("");
    assert(mqttbytes_packet_set(p, &f).status == MQTTBYTES_OK);
    assert(mqttbytes_packet_get(p, &f, NULL).status == MQTTBYTES_OK);
    assert(f.version == 4 && f.username.data && f.password.data);
    assert(!f.username.len && !f.password.len);
    mqttbytes_packet_free(p);
    mqttbytes_packet_free(NULL);
}

static void test_filters(void) {
    MqttFilter filters[] = {{TEXT("room/+"), 2, 1, 1, 2}, {TEXT("#"), 0, 0, 0, 0}};
    MqttFields f = {0};
    f.version = 5;
    f.kind = MQTTBYTES_SUBSCRIBE;
    f.packet_id = 55;
    f.filters = filters;
    f.filter_count = 2;
    MqttPacket *p = NULL;
    assert(mqttbytes_packet_new(&f, &p).status == MQTTBYTES_OK);
    MqttFields view;
    assert(mqttbytes_packet_get(p, &view, NULL).status == MQTTBYTES_OK);
    assert(view.filter_count == 2 && view.filters[0].qos == 2 && view.filters[0].no_local);
    assert(view.filters[0].retain_as_published && view.filters[0].retain_handling == 2);
    assert(view.filters[1].qos == 0 && !view.filters[1].no_local);
    mqttbytes_packet_free(p);
    f.version = 4;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_ARGUMENT);
    f.version = 5;
    filters[0].qos = 3;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_QOS);
}

static void test_rejections(void) {
    MqttFields f = {0};
    f.version = 5;
    f.kind = MQTTBYTES_PUBACK;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_PACKET_ID);
    f.packet_id = 7;
    f.reason = 255;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_REASON);
    f = (MqttFields){0};
    f.version = 5;
    f.kind = MQTTBYTES_PUBLISH;
    f.topic = (MqttBytes)TEXT("\xff");
    uint8_t out[16] = {0xaa};
    assert(mqttbytes_encode(&f, out, sizeof(out)).status == MQTTBYTES_INVALID_UTF8 && out[0] == 0xaa);
    f.topic = (MqttBytes)TEXT("t");
    MqttProperty prop = {MQTTBYTES_TOPIC_ALIAS, 65537, {0}, {0}};
    f.properties = &prop;
    f.property_count = 1;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_PROPERTY);
    prop.id = MQTTBYTES_PAYLOAD_FORMAT_INDICATOR;
    prop.number = 256;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_PROPERTY);
    f.properties = NULL;
    assert(mqttbytes_encoded_len(&f).status == MQTTBYTES_INVALID_ARGUMENT);
    assert(mqttbytes_encoded_len(NULL).status == MQTTBYTES_INVALID_ARGUMENT);
    assert(mqttbytes_inspect(5, (MqttBytes){NULL, 1}, 0).status == MQTTBYTES_INVALID_ARGUMENT);
}

int main(void) {
    assert(mqttbytes_abi_version() == MQTTBYTES_ABI_VERSION);
    const uint32_t required = MQTTBYTES_CAP_V4 | MQTTBYTES_CAP_V5 | MQTTBYTES_CAP_VISIT;
    assert((mqttbytes_capabilities() & required) == required);
    test_visit();
    test_builder();
    test_filters();
    test_rejections();
    return 0;
}
