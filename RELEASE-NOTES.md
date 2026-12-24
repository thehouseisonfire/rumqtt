# rumqttc-next 0.35.1-alpha

MQTT 5 clients now allocate outgoing QoS 1 and QoS 2 publish tracking as
needed. Idle and QoS 0-only clients use less memory when the broker omits
Receive Maximum. Clients reuse tracking storage between bursts and reclaim
larger buffers during reconnect cleanup.
