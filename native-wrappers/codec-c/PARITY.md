# Standalone codec parity

Scope covers the [v4](../../mqttbytes-v4/src/borrowed.rs) and
[v5](../../mqttbytes-v5/src/borrowed.rs) borrowed packet codecs and
[`mqttbytes.h`](include/mqttbytes.h). This inventory is independent of the
[managed client ledger](../wrapper-core/PARITY.md). The standalone ABI handles
both traffic directions. It validates wire packets without tracking broker
negotiation, packet identifier allocation or session state.

## Packet fields

The kind values follow the control packet tables in
[MQTT 3.1.1 §2.2.1](../../docs/spec/mqtt-v3.1.1.md) and
[MQTT 5 §2.1.2](../../docs/spec/mqtt-v5.0.md). All rows carry
`version` and `kind`. Every v5 packet except the two PING packets has a
`properties` array and `property_count`. Leave inapplicable fields zero.

| Kind | MQTT 3.1.1 fields | MQTT 5 differences |
| --- | --- | --- |
| 1 CONNECT | Clean Session, keep alive, client ID, credentials, Will | Clean Start, password alone, Will properties |
| 2 CONNACK | `session_present`, `reason` (return code) | Reason code |
| 3 PUBLISH | `dup`, `qos`, `retain`, `topic`, `packet_id` for QoS 1/2, `payload` | Empty topic with alias |
| 4 PUBACK, 5 PUBREC | `packet_id` | Adds `reason` |
| 6 PUBREL, 7 PUBCOMP | `packet_id` | Adds `reason` |
| 8 SUBSCRIBE | `packet_id`, `filters`, `filter_count` | Per-filter options below |
| 9 SUBACK | `packet_id`, `reasons` (return codes) | Reason codes |
| 10 UNSUBSCRIBE | `packet_id`, `filters`, `filter_count` | Same |
| 11 UNSUBACK | `packet_id` | Adds `reasons` |
| 12 PINGREQ, 13 PINGRESP | No fields | Same |
| 14 DISCONNECT | No fields | Adds `reason` |
| 15 AUTH | Unavailable | `reason` |

- The version selects the protocol name and level. The native codec supplies
  reserved bits, fixed flags, length prefixes and presence flags.
- CONNECT carries `clean_start`, `keep_alive`, `client_id`, `username` and
  `password`. It uses non-NULL pointers to distinguish absent and present empty
  credentials. Username is UTF-8 and password is binary. V4 requires username
  with password. A non-NULL `will_topic` selects the Will with binary
  `will_payload`, `will_qos`, `will_retain` and, in v5,
  `will_properties` and `will_property_count`.
- Each SUBSCRIBE filter has UTF-8 `path` and `qos`. V5 also carries
  `no_local`, `retain_as_published` and `retain_handling` (0, 1, 2).
  UNSUBSCRIBE uses only `path`. Arrays retain order.
- A zero PUBLISH identifier indicates absence. Other identifiers are nonzero.
  Reason defaults and empty property sections follow native semantic decoding.
  The owned wire view preserves explicit versus omitted default bytes.

## Wire reason codes

Values are decimal. `reasons` is a byte slice in filter order. Other packets
use the single `reason` byte. Validation belongs to the native packet codecs.

| Packet | Level 4 | Level 5 |
| --- | --- | --- |
| CONNACK | 0–5 | 0, 128–138, 140, 144, 149, 151, 153–157, 159 |
| PUBACK, PUBREC | — | 0, 16, 128, 131, 135, 144, 145, 151, 153 |
| PUBREL, PUBCOMP | — | 0, 146 |
| SUBACK | 0–2, 128 | 0–2, 128, 131, 135, 143, 145, 151, 158, 161, 162 |
| UNSUBACK | — | 0, 17, 128, 131, 135, 143, 145 |
| DISCONNECT | — | 0, 4, 128–131, 135, 137, 139, 141–144, 147–162 |
| AUTH | — | 0, 24, 25 |

## MQTT 5 property inventory

Each `MqttProperty` uses the numeric wire `id`. Numeric conversions are
checked before validation. The [conversion table](src/properties.rs) maps
both directions. Duplicate User Properties are retained, as are repeated
Subscription Identifiers on PUBLISH. Native location and value rules apply.

| Slot | IDs and names |
| --- | --- |
| `number`, byte | 1 Payload Format Indicator, 23 Request Problem Information, 25 Request Response Information |
| `number`, byte | 36 Maximum QoS, 37 Retain Available, 40 Wildcard Subscription Available |
| `number`, byte | 41 Subscription Identifiers Available, 42 Shared Subscription Available |
| `number`, two bytes | 19 Server Keep Alive, 33 Receive Maximum, 34 Topic Alias Maximum, 35 Topic Alias |
| `number`, four bytes | 2 Message Expiry Interval, 17 Session Expiry Interval |
| `number`, four bytes | 24 Will Delay Interval, 39 Maximum Packet Size |
| `number`, variable integer | 11 Subscription Identifier |
| `value`, UTF-8 | 3 Content Type, 8 Response Topic, 18 Assigned Client Identifier, 21 Authentication Method |
| `value`, UTF-8 | 26 Response Information, 28 Server Reference, 31 Reason String |
| `value`, binary | 9 Correlation Data, 22 Authentication Data |
| `key` and `value`, UTF-8 | 38 User Property |

## Evidence and bounds

[Wire fixtures](tests/packets.rs) cover all 14 v4 and 15 v5 kinds, the above
properties and legal codes, canonical re-encoding, original wire preservation,
framing and failure boundaries. The [C consumer](tests/consumer.c) exercises
the public layout, callbacks, presence, ownership, atomic edits and errors.
The [header test](tests/header.rs) checks generated declarations.
The [binding limits](README.md#limits-and-abi) restrict very large collections.
The client parity audit does not count these standalone mappings.
