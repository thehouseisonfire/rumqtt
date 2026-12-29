# TODO12 codec performance

The baseline is commit `61a85e7ff74a90abcb5fac44555b689c78017801`, the tip of
`main` before this change was applied. The baseline and candidate use the
same benchmark source, optimized workspace profile, and dependency versions
for the measured workloads. The baseline checkout needs the updated benchmark
source, manifest, and workspace lockfile entries to build the harness.

The measurements were recorded on Linux x86-64 using Rust 1.100.1
(`20ddd0171`, LLVM 23.1.5) and a 13th Gen Intel Core i5-13500H. Both binaries
ran pinned to logical CPU 2 with the powersave governor. Each case ran one
warmup per binary followed by 16 paired samples, alternating which binary ran
first. The reported change is the median of paired latency changes. The 95%
interval is a paired bootstrap of that median.

The mixed corpus contains every control-packet class in both protocols. It
includes empty and short payloads and both sides of the 127/128 and
16,383/16,384 Remaining Length transitions. Isolated PUBLISH cases cover 64-byte
and 16-KiB payloads and the transition to a four-byte Remaining Length.
Two reused-buffer MQTT 5 PUBLISH cases use a three-byte payload and ASCII
Topic Names of 16 and 128 bytes to isolate topic validation.
The MQTT 5 handshake cases encode a CONNECT with options and a Will, a
CONNACK with broker capabilities, and a CONNACK with an empty property section
into a reused output buffer.
The repeated corpus exercises SUBSCRIBE topic filters, MQTT 5 User Properties
and Subscription Identifiers. The 512-byte literal filter in both versions
and the 16-KiB MQTT 5 text payload with Payload Format Indicator 1 also use a
single reused output buffer to isolate encoding costs. The gate also measures
owned, framed, and in-memory Tokio stream decoding for marked 16-KiB and
approximately 2-MiB MQTT 5 text payloads. The isolated control-packet cases
cover owned PINGREQ and PINGRESP decoding in both versions and compact
MQTT 5 PUBACK encoding into a reused buffer. Six cases decode the same
four-byte PUBACK with packet identifier 0x1234 in both versions through
`Packet::read`, the Tokio decoder, and `PubAck::read`. Each standalone
PUBACK sample parses the fixed header once and clones a shared `Bytes`
handle for each read. In both versions, the isolated UNSUBSCRIBE cases
measure owned decoding and reused-buffer encoding with 16 distinct 16-byte
filters. The other ACK cases cover owned decoding and
reused-buffer encoding of a 512-reason MQTT 3.1.1 SUBACK, owned decoding and
encoding of 32-reason MQTT 5 SUBACK and UNSUBACK packets, and owned MQTT 5
PUBACK and DISCONNECT decoding with a 256-byte Reason String.
The other standalone cases call MQTT 3.1.1 `Subscribe::read` on a frame with
32 4-KiB literal filters and MQTT 5 `PublishProperties::read` on a property
section with 32 User Properties whose values are 4 KiB each. Both use a
shared input buffer and include allocation and drop of the owned result.

The outgoing-limit cases set a 4 KiB cap. They measure reused-buffer encoding
of accepted 64-byte PUBLISH and repeated-field packets in both versions, and
rejection of a 32 KiB MQTT 3.1.1 SUBSCRIBE filter and MQTT 5 PUBLISH with
256 KiB of User Property string data. Rejection cases report latency without a
wire throughput value because they write no bytes.

MQTT 5 encode cases and the MQTT 3.1.1 isolated SUBACK and UNSUBSCRIBE cases construct
owned packets directly. Fixture tests check that those packets serialize to
the expected bytes on both revisions. Decode cases use the wire corpus so
each revision receives the same original bytes.

- `owned-*` calls `Packet::read` or `Packet::write` directly.
- `standalone-decode` calls the corresponding standalone owned reader.
- `framed-*` calls the public Tokio `Decoder` or `Encoder` implementation.
- `stream-*` exercises the same Tokio `Framed` state machine as the clients
  over an in-memory transport. The retained case keeps all decoded PUBLISH
  packets alive after releasing the receive stream.

Allocation metrics count calls, bytes, and peak live bytes within each sample,
including receive and output buffer preparation. Peak and retained bytes are
relative to the allocation state before the sample. The integration tests
also verify that the owned PUBLISH topic, payload, and MQTT 5 correlation data
point into the original receive buffer. Shared validation visits property and
filter sequences once on the owned decode path and materializes the owned
fields during that visit. The owned ACK decoders in both versions convert each
reason byte as it is validated. They validate the first reason before reserving
up to 32 entries, then grow the list as further reasons pass validation. The
owned ACK encoders size typed lists by their length and fill the output buffer
directly.

## Reproduction

Copy `benchmarks/src/bin/todo12-codec-bench.rs` and `benchmarks/Cargo.toml`
from the candidate into the baseline checkout. With the baseline dependencies
cached, run the following in the baseline checkout before building.

```sh
cargo update --workspace --offline
git diff -- Cargo.lock
```

The lockfile diff should add `futures-util` and `tokio-util` to the
`benchmarks` package's dependency list. Both packages already have pinned
entries in the baseline lockfile. Keep those versions and checksums.

Build both binaries with `cargo build --locked --release -p benchmarks --bin
todo12-codec-bench` against their respective source trees. Run the comparison
on an available CPU. Add `--focused` to run only the long-filter, PUBLISH
with varied topic sizes or marked UTF-8 payloads, isolated control-packet,
standalone decode and outgoing-limit cases.

```sh
python3 benchmarks/results/todo12-codec/compare.py \
  /path/to/baseline/todo12-codec-bench /path/to/candidate/todo12-codec-bench \
  --cpu 2 --samples 16 --check --output /tmp/todo12-measurements
```

The per-sample data is in [baseline.jsonl](baseline.jsonl) and
[target.jsonl](target.jsonl).
Each paired sample must agree on the operation count and wire-byte total.
Report intentional changes in wire size separately from the latency gate.

## Results

All 120 cases passed `--check` against the baseline. Each of the 1,920
pairs agreed on operation count and wire bytes. The largest paired median
latency increase was 2.25% for MQTT 3.1.1 owned encoding of a PUBLISH
with a 2,097,135-byte payload.
No workload increased median allocation calls, allocated bytes, peak live
bytes or retained bytes.

### Compact acknowledgements

MQTT 3.1.1 decodes identifier-only acknowledgements in the receive buffer.
For PUBACK, paired median latency fell 15.97% for buffered decoding and
13.74% for Tokio decoding. Standalone reads were unchanged within measurement
noise (+0.07%, 95% interval −0.12% to +0.26%). For MQTT 5 the corresponding
changes were −20.24%, −14.95% and −9.17%. Both standalone readers verify the
supplied header, wire header, exact frame length and nonzero packet identifier.
MQTT 5 ACKs with explicit reasons or properties use the shared ACK parser.

### PUBLISH

Both MQTT versions search for NUL, `+` and `#` together. With `alloc`, topics
of at least 16 bytes use `memchr3`. MQTT 3.1.1 splits the validated topic and
payload in the receive buffer before freezing the two ranges. MQTT 5 writes
a single zero Property Length directly when preflight finds no properties.

MQTT 3.1.1 framed decoding of a 64-byte payload was within measurement
noise (−0.42%, 95% interval −0.92% to +0.63%). MQTT 5 reused-buffer encoding
took 9.57% less time with a 16-byte topic and 25.24% less time with a
128-byte topic. An earlier 64-pair comparison of the first two workloads
measured changes of −2.27% (95% interval −2.71% to −1.72%) and −5.66%
(−6.52% to −3.94%), respectively. The 128-byte topic measured −20.21%
(−20.71% to −19.73%) in that earlier comparison.

The six marked-text decode workloads had paired median changes from
+0.06% to +0.40%. The owned and Tokio codecs preserve the previous receive
behavior. Borrowed decode checks marked text, and MQTT 5 clients can enable
the same check with `MqttOptions::set_validate_incoming_publish_payload(true)`.

The owned encoder preserves the caller's responsibility for valid UTF-8 when
setting Payload Format Indicator 1. The high-level client can check raw bytes
before enqueueing through `PublishOptions::validate_payload(true)`. The
borrowed encoder checks the payload during preflight.

### Repeated fields

The baseline decoder reads 22 of the 32 Subscription Identifiers in the
repeated-field PUBLISH and treats the remaining identifier bytes as payload.
The encode fixture supplies all 32 identifiers and the same four-byte payload
to both revisions, including when the framing workloads clone the packet.
Allocation counts and bytes are equal in all three repeated-field encode
modes. Paired median latency fell 33.50% for owned encoding, 8.00% for
framed encoding and 6.85% for stream encoding.

For MQTT 3.1.1 SUBACK with 512 reasons, allocation calls fell from seven to
five per decode. Reused-buffer encoding eliminated the temporary reason
buffer. MQTT 5 SUBACK and UNSUBACK with 32 reasons each use one allocation
per decode, down from three. The MQTT 5 allocation test also verifies
rejection of a 1 MiB reason list with an invalid first code without allocating.

### Full comparison

| Protocol | Mode | Payload | Median baseline ns/op | Median target ns/op | Paired change (95% CI) | MiB/s baseline → target | Allocations/op baseline → target | Allocated bytes/op baseline → target | Peak bytes baseline → target | Retained bytes baseline → target |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| v4 | standalone-decode | SUBSCRIBE (32 4-KiB filters) | 9892.64 | 6837.10 | -31.01% (-31.27, -30.73) | 12645.50 → 18296.83 | 36.0004 → 36.0004 | 133018.2396 → 133018.2396 | 263,294 → 263,294 | 0 → 0 |
| v4 | owned-decode | mixed | 563.85 | 560.10 | -0.81% (-1.33, +1.03) | 2808.29 → 2827.07 | 0.3500 → 0.3000 | 1668.8004 → 1668.2504 | 166,035,169 → 166,035,169 | 0 → 0 |
| v4 | owned-decode | repeated | 792.39 | 629.06 | -20.59% (-20.87, -20.12) | 200.99 → 253.18 | 18.0002 → 18.0002 | 1239.0040 → 1239.0040 | 1,671,288 → 1,671,288 | 0 → 0 |
| v4 | owned-decode | 64 | 72.97 | 72.80 | -0.37% (-1.41, +1.11) | 1071.72 → 1074.24 | 0.0000 → 0.0000 | 82.0002 → 82.0002 | 16,400,040 → 16,400,040 | 0 → 0 |
| v4 | owned-decode | 16384 | 5144.99 | 5044.40 | -0.41% (-3.41, +0.91) | 3040.65 → 3102.07 | 0.0004 → 0.0004 | 16404.0080 → 16404.0080 | 82,020,040 → 82,020,040 | 0 → 0 |
| v4 | owned-decode | 2097135 | 665554.70 | 672695.20 | -0.54% (-0.96, +0.68) | 3005.02 → 2973.12 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v4 | owned-decode | 2097136 | 686819.40 | 697976.04 | +1.48% (-1.47, +2.67) | 2911.98 → 2865.44 | 0.0417 → 0.0417 | 2097157.8333 → 2097157.8333 | 100,663,576 → 100,663,576 | 0 → 0 |
| v4 | owned-encode | mixed | 563.16 | 567.17 | -1.46% (-3.54, +1.17) | 2812.07 → 2791.83 | 0.0505 → 0.0004 | 1660.7722 → 1660.7185 | 166,071,626 → 166,071,618 | 0 → 0 |
| v4 | owned-encode | repeated | 203.69 | 166.66 | -18.28% (-19.21, -17.13) | 781.88 → 955.64 | 0.0042 → 0.0042 | 167.2862 → 167.2862 | 1,671,601 → 1,671,601 | 0 → 0 |
| v4 | owned-encode | 64 | 49.75 | 43.66 | -12.15% (-13.55, -11.01) | 1571.97 → 1791.39 | 0.0000 → 0.0000 | 82.0014 → 82.0014 | 16,400,274 → 16,400,274 | 0 → 0 |
| v4 | owned-encode | 16384 | 5649.50 | 5718.91 | -1.69% (-3.00, +1.36) | 2769.21 → 2735.62 | 0.0008 → 0.0008 | 16407.3192 → 16407.3192 | 82,036,596 → 82,036,596 | 0 → 0 |
| v4 | owned-encode | 2097135 | 750655.94 | 756614.88 | +2.25% (+1.09, +3.99) | 2664.34 → 2643.36 | 0.0833 → 0.0833 | 2140849.7292 → 2140849.7292 | 102,760,787 → 102,760,787 | 0 → 0 |
| v4 | owned-encode | 2097136 | 695695.24 | 696800.33 | -0.23% (-1.10, +2.42) | 2874.83 → 2870.27 | 0.0833 → 0.0833 | 2140851.7708 → 2140851.7708 | 102,760,885 → 102,760,885 | 0 → 0 |
| v4 | framed-decode | mixed | 577.56 | 576.72 | +0.12% (-0.96, +1.21) | 2741.59 → 2745.59 | 0.3500 → 0.3000 | 1668.8004 → 1668.2504 | 166,035,169 → 166,035,169 | 0 → 0 |
| v4 | framed-decode | repeated | 798.92 | 636.23 | -20.53% (-20.88, -20.34) | 199.35 → 250.32 | 18.0002 → 18.0002 | 1239.0040 → 1239.0040 | 1,671,288 → 1,671,288 | 0 → 0 |
| v4 | framed-decode | 64 | 72.92 | 72.67 | -0.42% (-0.92, +0.63) | 1072.50 → 1076.18 | 0.0000 → 0.0000 | 82.0002 → 82.0002 | 16,400,040 → 16,400,040 | 0 → 0 |
| v4 | framed-decode | 16384 | 5159.30 | 5211.82 | +1.18% (-0.43, +1.66) | 3032.21 → 3001.65 | 0.0004 → 0.0004 | 16404.0080 → 16404.0080 | 82,020,040 → 82,020,040 | 0 → 0 |
| v4 | framed-decode | 2097135 | 664183.04 | 664501.86 | -0.58% (-1.50, +0.61) | 3011.22 → 3009.78 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v4 | framed-decode | 2097136 | 666143.71 | 666760.35 | -0.05% (-0.83, +1.00) | 3002.36 → 2999.59 | 0.0417 → 0.0417 | 2097157.8333 → 2097157.8333 | 100,663,576 → 100,663,576 | 0 → 0 |
| v4 | framed-encode | mixed | 562.62 | 563.66 | +0.24% (-0.55, +0.97) | 2814.37 → 2809.18 | 0.3505 → 0.3004 | 1663.8722 → 1663.8184 | 166,071,658 → 166,071,651 | 0 → 0 |
| v4 | framed-encode | repeated | 646.91 | 611.32 | -5.72% (-6.04, -5.36) | 246.19 → 260.53 | 16.5042 → 16.5042 | 791.2862 → 791.2862 | 1,672,849 → 1,672,849 | 0 → 0 |
| v4 | framed-encode | 64 | 64.66 | 61.58 | -4.54% (-5.52, -3.74) | 1209.36 → 1269.89 | 0.0000 → 0.0000 | 82.0014 → 82.0014 | 16,400,274 → 16,400,274 | 0 → 0 |
| v4 | framed-encode | 16384 | 5171.30 | 5160.55 | +0.45% (-1.43, +1.11) | 3025.17 → 3031.47 | 0.0008 → 0.0008 | 16407.3192 → 16407.3192 | 82,036,596 → 82,036,596 | 0 → 0 |
| v4 | framed-encode | 2097135 | 685665.11 | 680307.91 | -0.28% (-0.99, +0.30) | 2916.88 → 2939.85 | 0.0833 → 0.0833 | 2140849.7292 → 2140849.7292 | 102,760,787 → 102,760,787 | 0 → 0 |
| v4 | framed-encode | 2097136 | 679253.80 | 679599.32 | +0.50% (-0.23, +1.46) | 2944.41 → 2942.92 | 0.0833 → 0.0833 | 2140851.7708 → 2140851.7708 | 102,760,885 → 102,760,885 | 0 → 0 |
| v4 | stream-decode | mixed | 663.99 | 660.71 | -1.00% (-1.82, -0.60) | 2384.73 → 2396.57 | 0.3502 → 0.3001 | 1669.1602 → 1668.6102 | 166,062,916 → 166,062,916 | 0 → 0 |
| v4 | stream-decode | repeated | 820.97 | 654.95 | -20.32% (-20.69, -19.73) | 194.00 → 243.17 | 18.0014 → 18.0014 | 1240.9200 → 1240.9200 | 1,690,408 → 1,690,408 | 0 → 0 |
| v4 | stream-decode | 64 | 96.54 | 96.33 | -0.43% (-0.71, +0.88) | 810.06 → 811.83 | 0.0001 → 0.0001 | 82.0960 → 82.0960 | 16,419,160 → 16,419,160 | 0 → 0 |
| v4 | stream-decode | 16384 | 5970.18 | 5925.40 | -0.59% (-1.18, -0.28) | 2620.38 → 2640.17 | 0.0030 → 0.0030 | 16411.1208 → 16411.1208 | 82,047,372 → 82,047,372 | 0 → 0 |
| v4 | stream-decode | 2097135 | 824725.44 | 815961.53 | -1.56% (-2.70, +0.28) | 2425.06 → 2451.10 | 0.3125 → 0.3125 | 2141245.7292 → 2141245.7292 | 102,771,563 → 102,771,563 | 0 → 0 |
| v4 | stream-decode | 2097136 | 796302.48 | 796454.91 | -0.07% (-0.47, +0.82) | 2511.61 → 2511.14 | 0.3125 → 0.3125 | 2141247.7708 → 2141247.7708 | 102,771,661 → 102,771,661 | 0 → 0 |
| v4 | stream-encode | mixed | 594.96 | 593.98 | -0.07% (-0.57, +1.45) | 2661.42 → 2665.82 | 0.3506 → 0.3005 | 1664.2320 → 1664.1782 | 166,099,405 → 166,099,398 | 0 → 0 |
| v4 | stream-encode | repeated | 678.70 | 634.61 | -6.47% (-6.73, -6.25) | 234.66 → 250.96 | 16.5055 → 16.5055 | 794.8406 → 794.8406 | 1,700,161 → 1,700,161 | 0 → 0 |
| v4 | stream-encode | 64 | 84.23 | 82.18 | -3.09% (-5.83, -0.46) | 928.43 → 951.67 | 0.0001 → 0.0001 | 82.1791 → 82.1791 | 16,427,586 → 16,427,586 | 0 → 0 |
| v4 | stream-encode | 16384 | 5360.85 | 5353.58 | -0.08% (-0.33, +0.10) | 2918.21 → 2922.17 | 0.0034 → 0.0034 | 16414.4320 → 16414.4320 | 82,063,928 → 82,063,928 | 0 → 0 |
| v4 | stream-encode | 2097135 | 779266.71 | 779338.73 | +0.08% (-0.48, +0.60) | 2566.52 → 2566.28 | 0.3542 → 0.3542 | 2184939.6250 → 2184939.6250 | 104,868,870 → 104,868,870 | 0 → 0 |
| v4 | stream-encode | 2097136 | 777565.05 | 776799.11 | +0.37% (-0.52, +0.76) | 2572.15 → 2574.68 | 0.3542 → 0.3542 | 2184941.7083 → 2184941.7083 | 104,868,970 → 104,868,970 | 0 → 0 |
| v4 | stream-decode | 16384 retained | 11062.13 | 11094.39 | +0.34% (-0.67, +0.90) | 1414.20 → 1410.09 | 3.0026 → 3.0026 | 41194.1936 → 41194.1936 | 165,010,928 → 165,010,928 | 82,980,040 → 82,980,040 |
| v4 | owned-encode-reused | 512-byte literal filter | 39.77 | 19.25 | -51.38% (-52.20, -50.38) | 12468.17 → 25757.16 | 0.0000 → 0.0000 | 0.0031 → 0.0031 | 1,352 → 1,352 | 0 → 0 |
| v4 | owned-decode | PUBACK | 23.99 | 20.20 | -15.97% (-17.47, -14.88) | 158.99 → 188.81 | 0.0000 → 0.0000 | 4.0000 → 4.0000 | 4,000,040 → 4,000,000 | 0 → 0 |
| v4 | framed-decode | PUBACK | 26.52 | 23.11 | -13.74% (-14.73, -11.86) | 143.82 → 165.10 | 0.0000 → 0.0000 | 4.0000 → 4.0000 | 4,000,040 → 4,000,000 | 0 → 0 |
| v4 | standalone-decode | PUBACK | 10.74 | 10.74 | +0.07% (-0.12, +0.26) | 355.05 → 355.08 | 0.0000 → 0.0000 | 0.0000 → 0.0000 | 28 → 28 | 0 → 0 |
| v4 | owned-decode | PINGREQ | 18.06 | 12.07 | -31.30% (-33.42, -30.29) | 105.60 → 158.01 | 0.0000 → 0.0000 | 2.0000 → 2.0000 | 2,000,040 → 2,000,000 | 0 → 0 |
| v4 | owned-decode | PINGRESP | 17.47 | 12.10 | -31.82% (-32.85, -30.23) | 109.15 → 157.64 | 0.0000 → 0.0000 | 2.0000 → 2.0000 | 2,000,040 → 2,000,000 | 0 → 0 |
| v4 | owned-decode | UNSUBSCRIBE (16 filters) | 890.08 | 699.49 | -21.49% (-21.90, -20.81) | 313.93 → 399.47 | 20.0000 → 20.0000 | 1245.0004 → 1245.0000 | 29,300,680 → 29,300,640 | 0 → 0 |
| v4 | owned-encode-reused | UNSUBSCRIBE (16 filters) | 129.38 | 106.89 | -16.91% (-20.02, -15.01) | 2159.74 → 2614.23 | 0.0001 → 0.0001 | 0.0043 → 0.0043 | 1,277 → 1,277 | 0 → 0 |
| v4 | owned-encode-reused | 64-byte PUBLISH (4 KiB limit) | 29.65 | 22.80 | -23.35% (-24.49, -22.42) | 2637.38 → 3430.47 | 0.0000 → 0.0000 | 0.0007 → 0.0007 | 356 → 356 | 0 → 0 |
| v4 | owned-encode-reused | repeated (4 KiB limit) | 172.23 | 130.73 | -24.20% (-24.97, -22.98) | 924.72 → 1218.23 | 0.0002 → 0.0002 | 0.0159 → 0.0159 | 1,926 → 1,926 | 0 → 0 |
| v5 | standalone-decode | PUBLISH properties (32 4-KiB values) | 11063.54 | 10795.50 | -2.42% (-2.93, -2.11) | 11315.18 → 11596.13 | 68.0004 → 68.0004 | 134010.2582 → 134010.2582 | 263,931 → 263,931 | 0 → 0 |
| v5 | owned-decode | mixed | 553.65 | 539.10 | -2.18% (-3.39, -0.92) | 2602.87 → 2673.13 | 0.5909 → 0.5455 | 1528.1367 → 1527.3185 | 166,220,235 → 166,220,235 | 0 → 0 |
| v5 | owned-decode | repeated | 3863.88 | 3470.04 | -10.23% (-11.01, -10.05) | 105.02 → 116.94 | 88.0002 → 88.0002 | 4681.5040 → 4681.5040 | 4,257,888 → 4,257,888 | 0 → 0 |
| v5 | owned-decode | 64 | 87.97 | 80.11 | -7.87% (-9.80, -7.17) | 899.84 → 988.07 | 0.0000 → 0.0000 | 83.0002 → 83.0002 | 16,600,040 → 16,600,040 | 0 → 0 |
| v5 | owned-decode | 16384 | 5166.42 | 5172.44 | -0.06% (-0.69, +0.38) | 3028.21 → 3024.70 | 0.0004 → 0.0004 | 16405.0080 → 16405.0080 | 82,025,040 → 82,025,040 | 0 → 0 |
| v5 | owned-decode | 2097134 | 636673.52 | 636377.14 | +0.02% (-0.41, +0.60) | 3141.34 → 3142.80 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v5 | owned-decode | 2097135 | 638287.05 | 639970.10 | -0.07% (-0.65, +0.47) | 3133.39 → 3125.17 | 0.0417 → 0.0417 | 2097157.8333 → 2097157.8333 | 100,663,576 → 100,663,576 | 0 → 0 |
| v5 | owned-encode | mixed | 486.20 | 484.86 | -0.25% (-0.50, +0.53) | 2963.97 → 2972.17 | 0.0003 → 0.0003 | 1511.5675 → 1511.5675 | 166,266,021 → 166,266,021 | 0 → 0 |
| v5 | owned-encode | repeated | 697.80 | 464.08 | -33.50% (-33.90, -33.27) | 581.53 → 874.39 | 0.0167 → 0.0167 | 426.0505 → 426.0505 | 4,260,505 → 4,260,505 | 0 → 0 |
| v5 | owned-encode | 64 | 53.47 | 45.91 | -14.74% (-15.31, -13.09) | 1480.33 → 1724.07 | 0.0000 → 0.0000 | 83.0024 → 83.0024 | 16,600,478 → 16,600,478 | 0 → 0 |
| v5 | owned-encode | 16384 | 4881.10 | 4866.34 | -0.02% (-0.95, +1.28) | 3205.23 → 3214.94 | 0.0008 → 0.0008 | 16408.3596 → 16408.3596 | 82,041,798 → 82,041,798 | 0 → 0 |
| v5 | owned-encode | 2097134 | 653110.85 | 655721.86 | +0.24% (-0.64, +1.22) | 3062.28 → 3050.08 | 0.0833 → 0.0833 | 2140853.9167 → 2140853.9167 | 102,760,988 → 102,760,988 | 0 → 0 |
| v5 | owned-encode | 2097135 | 655117.85 | 656545.99 | -0.03% (-1.06, +0.70) | 3052.89 → 3046.25 | 0.0833 → 0.0833 | 2140855.9375 → 2140855.9375 | 102,761,085 → 102,761,085 | 0 → 0 |
| v5 | framed-decode | mixed | 544.96 | 531.20 | -2.56% (-3.05, -2.25) | 2644.40 → 2712.90 | 0.5909 → 0.5455 | 1528.1367 → 1527.3185 | 166,220,235 → 166,220,235 | 0 → 0 |
| v5 | framed-decode | repeated | 3859.73 | 3459.98 | -9.93% (-10.74, -9.50) | 105.13 → 117.28 | 88.0002 → 88.0002 | 4681.5040 → 4681.5040 | 4,257,888 → 4,257,888 | 0 → 0 |
| v5 | framed-decode | 64 | 98.03 | 90.44 | -8.78% (-10.40, -6.78) | 807.42 → 875.18 | 0.0000 → 0.0000 | 83.0002 → 83.0002 | 16,600,040 → 16,600,040 | 0 → 0 |
| v5 | framed-decode | 16384 | 4947.98 | 4942.65 | +0.27% (-0.75, +1.78) | 3161.90 → 3165.34 | 0.0004 → 0.0004 | 16405.0080 → 16405.0080 | 82,025,040 → 82,025,040 | 0 → 0 |
| v5 | framed-decode | 2097134 | 635715.47 | 642206.84 | +0.45% (-0.24, +1.05) | 3146.07 → 3114.27 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v5 | framed-decode | 2097135 | 656496.35 | 650856.52 | +0.01% (-1.06, +0.62) | 3046.49 → 3072.98 | 0.0417 → 0.0417 | 2097157.8333 → 2097157.8333 | 100,663,576 → 100,663,576 | 0 → 0 |
| v5 | framed-encode | mixed | 518.33 | 523.78 | +0.56% (-0.39, +1.76) | 2780.29 → 2751.31 | 0.5458 → 0.5458 | 1516.8885 → 1516.8885 | 166,266,384 → 166,266,384 | 0 → 0 |
| v5 | framed-encode | repeated | 3039.46 | 2794.65 | -8.00% (-8.15, -7.92) | 133.51 → 145.20 | 82.0168 → 82.0168 | 2778.0529 → 2778.0529 | 4,263,377 → 4,263,377 | 0 → 0 |
| v5 | framed-encode | 64 | 62.38 | 56.10 | -10.33% (-10.71, -9.41) | 1268.89 → 1410.94 | 0.0000 → 0.0000 | 83.0026 → 83.0026 | 16,600,526 → 16,600,526 | 0 → 0 |
| v5 | framed-encode | 16384 | 4733.92 | 4789.41 | +1.03% (+0.39, +1.80) | 3304.88 → 3266.59 | 0.0012 → 0.0012 | 16408.3692 → 16408.3692 | 82,041,846 → 82,041,846 | 0 → 0 |
| v5 | framed-encode | 2097134 | 653050.31 | 658063.51 | +0.33% (-0.81, +1.40) | 3062.57 → 3039.23 | 0.1250 → 0.1250 | 2140854.9167 → 2140854.9167 | 102,761,036 → 102,761,036 | 0 → 0 |
| v5 | framed-encode | 2097135 | 651527.22 | 650935.14 | -0.41% (-0.74, +0.03) | 3069.73 → 3072.51 | 0.1250 → 0.1250 | 2140856.9375 → 2140856.9375 | 102,761,133 → 102,761,133 | 0 → 0 |
| v5 | stream-decode | mixed | 634.84 | 622.02 | -2.30% (-2.68, -1.14) | 2270.01 → 2316.80 | 0.5910 → 0.5456 | 1528.4641 → 1527.6460 | 166,248,019 → 166,248,019 | 0 → 0 |
| v5 | stream-decode | repeated | 3859.36 | 3497.13 | -9.24% (-9.70, -8.92) | 105.14 → 116.03 | 88.0014 → 88.0014 | 4683.4200 → 4683.4200 | 4,277,008 → 4,277,008 | 0 → 0 |
| v5 | stream-decode | 64 | 122.59 | 110.92 | -7.87% (-10.06, -6.86) | 645.70 → 713.62 | 0.0001 → 0.0001 | 83.0960 → 83.0960 | 16,619,160 → 16,619,160 | 0 → 0 |
| v5 | stream-decode | 16384 | 5681.26 | 5679.94 | -0.61% (-1.63, +1.07) | 2753.80 → 2754.44 | 0.0030 → 0.0030 | 16412.1210 → 16412.1210 | 82,052,373 → 82,052,373 | 0 → 0 |
| v5 | stream-decode | 2097134 | 771162.50 | 769150.59 | +0.05% (-0.96, +0.66) | 2593.49 → 2600.28 | 0.3125 → 0.3125 | 2141245.7292 → 2141245.7292 | 102,771,563 → 102,771,563 | 0 → 0 |
| v5 | stream-decode | 2097135 | 770778.57 | 770452.58 | +0.28% (-0.24, +0.68) | 2594.79 → 2595.88 | 0.3125 → 0.3125 | 2141247.7708 → 2141247.7708 | 102,771,661 → 102,771,661 | 0 → 0 |
| v5 | stream-encode | mixed | 553.69 | 554.88 | +0.30% (-0.67, +0.39) | 2602.69 → 2597.14 | 0.5459 → 0.5459 | 1517.2159 → 1517.2159 | 166,294,168 → 166,294,168 | 0 → 0 |
| v5 | stream-encode | repeated | 3123.82 | 2912.65 | -6.85% (-6.99, -6.66) | 129.90 → 139.32 | 82.0181 → 82.0181 | 2781.6073 → 2781.6073 | 4,290,689 → 4,290,689 | 0 → 0 |
| v5 | stream-encode | 64 | 95.51 | 92.68 | -2.48% (-3.67, -1.99) | 828.73 → 854.11 | 0.0001 → 0.0001 | 83.1804 → 83.1804 | 16,627,838 → 16,627,838 | 0 → 0 |
| v5 | stream-encode | 16384 | 5196.72 | 5207.31 | +0.51% (-0.42, +0.76) | 3010.56 → 3004.43 | 0.0038 → 0.0038 | 16415.4822 → 16415.4822 | 82,069,179 → 82,069,179 | 0 → 0 |
| v5 | stream-encode | 2097134 | 740808.96 | 742852.71 | +0.27% (-0.26, +0.67) | 2699.76 → 2692.33 | 0.3958 → 0.3958 | 2184944.8125 → 2184944.8125 | 104,869,119 → 104,869,119 | 0 → 0 |
| v5 | stream-encode | 2097135 | 741283.64 | 740207.43 | +0.11% (-0.89, +0.47) | 2698.04 → 2701.96 | 0.3958 → 0.3958 | 2184946.8750 → 2184946.8750 | 104,869,218 → 104,869,218 | 0 → 0 |
| v5 | stream-decode | 16384 retained | 10890.37 | 10857.84 | -0.17% (-1.33, +0.49) | 1436.60 → 1440.90 | 3.0026 → 3.0026 | 41444.1936 → 41444.1936 | 166,260,928 → 166,260,928 | 84,225,040 → 84,225,040 |
| v5 | owned-encode-reused | 512-byte literal filter | 38.71 | 27.18 | -29.37% (-30.34, -28.94) | 12836.73 → 18280.79 | 0.0000 → 0.0000 | 0.0024 → 0.0024 | 1,465 → 1,465 | 0 → 0 |
| v5 | owned-decode | PUBACK | 33.75 | 26.89 | -20.24% (-25.18, -19.76) | 113.01 → 141.87 | 0.0000 → 0.0000 | 4.0000 → 4.0000 | 4,000,040 → 4,000,000 | 0 → 0 |
| v5 | framed-decode | PUBACK | 46.04 | 39.35 | -14.95% (-15.67, -13.51) | 82.86 → 96.94 | 0.0000 → 0.0000 | 4.0000 → 4.0000 | 4,000,040 → 4,000,000 | 0 → 0 |
| v5 | standalone-decode | PUBACK | 12.46 | 11.20 | -9.17% (-11.09, -8.29) | 306.12 → 340.50 | 0.0000 → 0.0000 | 0.0000 → 0.0000 | 28 → 28 | 0 → 0 |
| v5 | owned-decode | PINGREQ | 20.57 | 14.20 | -30.86% (-32.79, -29.91) | 92.71 → 134.30 | 0.0000 → 0.0000 | 2.0000 → 2.0000 | 2,000,040 → 2,000,000 | 0 → 0 |
| v5 | owned-decode | PINGRESP | 20.62 | 14.22 | -31.20% (-32.96, -30.04) | 92.48 → 134.18 | 0.0000 → 0.0000 | 2.0000 → 2.0000 | 2,000,040 → 2,000,000 | 0 → 0 |
| v5 | owned-decode | UNSUBSCRIBE (16 filters) | 886.92 | 719.01 | -19.02% (-19.55, -18.54) | 316.13 → 389.95 | 20.0000 → 20.0000 | 1246.0004 → 1246.0000 | 29,400,680 → 29,400,640 | 0 → 0 |
| v5 | owned-encode-reused | UNSUBSCRIBE (16 filters) | 133.24 | 120.92 | -9.33% (-11.28, -6.57) | 2104.32 → 2318.64 | 0.0001 → 0.0001 | 0.0051 → 0.0051 | 1,526 → 1,526 | 0 → 0 |
| v5 | owned-encode-reused | 64-byte PUBLISH (4 KiB limit) | 41.74 | 30.10 | -28.14% (-29.00, -27.34) | 1896.29 → 2629.31 | 0.0000 → 0.0000 | 0.0011 → 0.0011 | 561 → 561 | 0 → 0 |
| v5 | owned-encode-reused | repeated (4 KiB limit) | 665.06 | 428.21 | -35.85% (-36.02, -35.18) | 610.15 → 947.65 | 0.0008 → 0.0008 | 0.0303 → 0.0303 | 6,056 → 6,056 | 0 → 0 |
| v4 | owned-encode-reused | 32 KiB filter (4 KiB limit, rejected) | 7.01 | 3.57 | -48.80% (-49.06, -48.28) | — | 0.0000 → 0.0000 | 0.3288 → 0.3288 | 65,865 → 65,865 | 0 → 0 |
| v5 | owned-encode-reused | 256 KiB User Properties (4 KiB limit, rejected) | 11.97 | 6.78 | -43.57% (-45.07, -41.94) | — | 0.0000 → 0.0000 | 1.7497 → 1.7497 | 524,911 → 524,911 | 0 → 0 |
| v4 | owned-encode-reused | SUBACK (512 reasons) | 41.38 | 20.40 | -50.67% (-50.86, -50.50) | 11916.08 → 24172.74 | 1.0000 → 0.0000 | 512.0024 → 0.0024 | 1,693 → 1,181 | 0 → 0 |
| v4 | owned-decode | SUBACK (512 reasons) | 698.21 | 535.89 | -23.23% (-23.54, -22.92) | 706.16 → 920.05 | 7.0000 → 5.0000 | 1533.0003 → 1509.0000 | 77,550,552 → 77,550,512 | 0 → 0 |
| v5 | owned-encode-reused | SUBACK (32 reasons) | 40.20 | 32.89 | -18.25% (-18.78, -17.27) | 877.79 → 1072.76 | 0.0000 → 0.0000 | 0.0009 → 0.0009 | 469 → 469 | 0 → 0 |
| v5 | owned-decode | SUBACK (32 reasons) | 144.57 | 72.71 | -50.06% (-50.28, -48.92) | 244.07 → 485.33 | 3.0000 → 1.0000 | 93.0002 → 69.0000 | 7,400,072 → 7,400,032 | 0 → 0 |
| v5 | owned-encode-reused | UNSUBACK (32 reasons) | 18.73 | 11.40 | -39.38% (-40.30, -37.67) | 1884.14 → 3095.04 | 0.0000 → 0.0000 | 0.0009 → 0.0009 | 469 → 469 | 0 → 0 |
| v5 | owned-decode | UNSUBACK (32 reasons) | 143.06 | 72.68 | -49.48% (-50.31, -48.94) | 246.66 → 485.51 | 3.0000 → 1.0000 | 93.0002 → 69.0000 | 7,400,072 → 7,400,032 | 0 → 0 |
| v5 | owned-decode | PUBACK (256-byte Reason String) | 157.76 | 142.61 | -9.60% (-10.90, -8.86) | 1614.06 → 1785.52 | 1.0000 → 1.0000 | 523.0004 → 523.0000 | 26,700,296 → 26,700,256 | 0 → 0 |
| v5 | owned-decode | DISCONNECT (256-byte Reason String) | 155.25 | 141.42 | -9.25% (-10.14, -8.27) | 1627.85 → 1787.07 | 1.0000 → 1.0000 | 521.0004 → 521.0000 | 26,500,296 → 26,500,256 | 0 → 0 |
| v5 | owned-encode-reused | PUBACK | 4.53 | 3.03 | -33.13% (-33.33, -33.02) | 842.68 → 1257.31 | 0.0000 → 0.0000 | 0.0004 → 0.0004 | 404 → 404 | 0 → 0 |
| v5 | owned-encode-reused | CONNECT (properties and Will) | 100.76 | 78.45 | -22.26% (-22.99, -21.51) | 1334.53 → 1714.13 | 0.0000 → 0.0000 | 0.0007 → 0.0007 | 669 → 669 | 0 → 0 |
| v5 | owned-encode-reused | CONNACK (capabilities) | 30.09 | 22.04 | -27.04% (-28.06, -25.32) | 1077.42 → 1471.40 | 0.0000 → 0.0000 | 0.0004 → 0.0004 | 434 → 434 | 0 → 0 |
| v5 | owned-encode-reused | CONNACK (no properties) | 4.77 | 4.10 | -13.86% (-17.87, -13.33) | 998.66 → 1161.80 | 0.0000 → 0.0000 | 0.0004 → 0.0004 | 405 → 405 | 0 → 0 |
| v5 | owned-encode-reused | 16-byte PUBLISH topic | 22.61 | 20.49 | -9.57% (-11.43, -7.69) | 1012.22 → 1117.03 | 0.0000 → 0.0000 | 0.0005 → 0.0005 | 459 → 459 | 0 → 0 |
| v5 | owned-encode-reused | 128-byte PUBLISH topic | 34.25 | 25.51 | -25.24% (-26.74, -24.21) | 3814.27 → 5121.17 | 0.0000 → 0.0000 | 0.0008 → 0.0008 | 691 → 691 | 0 → 0 |
| v5 | owned-encode-reused | 16-KiB text | 133.12 | 124.12 | -6.76% (-6.86, -6.69) | 117537.88 → 126060.25 | 0.0000 → 0.0000 | 0.1107 → 0.1107 | 33,205 → 33,205 | 0 → 0 |
| v5 | stream-encode | 16-KiB text | 5055.25 | 4996.76 | -1.14% (-1.77, -0.51) | 3095.18 → 3131.42 | 0.0038 → 0.0038 | 16417.4826 → 16417.4826 | 82,079,181 → 82,079,181 | 0 → 0 |
| v5 | owned-decode | 16-KiB text | 4794.35 | 4835.16 | +0.40% (-0.02, +1.37) | 3263.62 → 3236.08 | 0.0004 → 0.0004 | 16407.0080 → 16407.0080 | 82,035,040 → 82,035,040 | 0 → 0 |
| v5 | owned-decode | 2-MiB text | 627598.17 | 631071.64 | +0.38% (-0.33, +1.01) | 3186.76 → 3169.22 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v5 | framed-decode | 16-KiB text | 4924.37 | 4913.63 | +0.24% (-0.26, +0.68) | 3177.45 → 3184.43 | 0.0004 → 0.0004 | 16407.0080 → 16407.0080 | 82,035,040 → 82,035,040 | 0 → 0 |
| v5 | framed-decode | 2-MiB text | 626915.69 | 627145.50 | +0.06% (-0.35, +0.61) | 3190.23 → 3189.06 | 0.0417 → 0.0417 | 2097155.8333 → 2097155.8333 | 100,663,480 → 100,663,480 | 0 → 0 |
| v5 | stream-decode | 16-KiB text | 5580.30 | 5560.53 | +0.10% (-0.31, +0.63) | 2803.97 → 2813.93 | 0.0030 → 0.0030 | 16414.1214 → 16414.1214 | 82,062,375 → 82,062,375 | 0 → 0 |
| v5 | stream-decode | 2-MiB text | 762259.66 | 766820.41 | +0.21% (-0.30, +0.89) | 2623.78 → 2608.18 | 0.3125 → 0.3125 | 2141245.7292 → 2141245.7292 | 102,771,563 → 102,771,563 | 0 → 0 |
