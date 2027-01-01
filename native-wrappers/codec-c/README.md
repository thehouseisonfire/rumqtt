# Standalone MQTT packet codec for C

`mqttbytes-c-next` builds the `mqttbytes` shared and static libraries with
[one C header](include/mqttbytes.h). It uses the borrowed Rust MQTT 3.1.1
and MQTT 5 codecs directly with their default features disabled. Both
protocols are always available. No client, socket, TLS library or async
runtime is required. The [managed C client](../c/README.md) has its own API.
Encoding a packet here has no effect on client or broker session state.

## Build and run

From the repository root, with Rust 1.89 or newer, CMake and a C11 compiler, run

```sh
cargo build --manifest-path native-wrappers/Cargo.toml --locked --release -p mqttbytes-c-next
cmake -S native-wrappers/codec-c -B native-wrappers/target/codec-tests -DCMAKE_INSTALL_LIBDIR=lib
cmake --build native-wrappers/target/codec-tests --config Release
ctest --test-dir native-wrappers/target/codec-tests -C Release --output-on-failure
cmake --install native-wrappers/target/codec-tests --config Release --prefix "$PWD/local"
```

CMake uses the Cargo artifacts in `native-wrappers/target/release`. Set
`-DMQTTBYTES_LIB_DIR=/absolute/path` for another target directory or a
standalone package build. On Linux, compile the [PUBLISH example](examples/publish.c)
against the installed library with

```sh
cc -std=c11 native-wrappers/codec-c/examples/publish.c -Ilocal/include \
    -Llocal/lib -Wl,-rpath,"$PWD/local/lib" -lmqttbytes -o local/publish
local/publish
```

On macOS, the dynamic library has install name `@rpath/libmqttbytes.dylib`.
For an executable in `local/bin`, link with `-Llocal/lib -lmqttbytes` and
`-Wl,-rpath,@loader_path/../lib`. The executable and library can then move
together. To test a fresh installation on macOS or Linux, run

```sh
native-wrappers/codec-c/tests/relocate.sh native-wrappers/target/codec-tests
```

The test links a C consumer against installed files, moves the installation,
clears loader path overrides and runs it. On macOS it also checks the library
identity and the consumer's recorded dependency with `otool`.

## Read a stream

Pass level 4 or 5 explicitly. `mqttbytes_inspect` checks the fixed header and
first frame extent. For full packet validation use `mqttbytes_visit` with a
NULL callback, or decode the packet. All three calls accept concatenated
input and a maximum **total** frame size in bytes. Zero selects the MQTT
maximum of 268,435,460 bytes. Set a smaller limit when processing peer data.

| Result status (prefix `MQTTBYTES_`) | Meaning of `size` |
| --- | --- |
| `OK` | First frame bytes consumed, or bytes measured/written when building |
| `INCOMPLETE` | Minimum additional bytes to continue the header, exact missing bytes once Remaining Length is known |
| `SIZE_LIMIT` | Declared total length, including the fixed header |
| `NO_SPACE` | Required output capacity |
| Other errors | Zero. The header defines argument, version, malformed packet, length, field and item limit errors. |

Advance the input cursor only on success. Invalid lengths inside a complete
frame are errors even if another packet follows. A nonzero status never
represents a partly decoded packet.

- `mqttbytes_decode` copies just the first complete frame into an opaque
  `MqttPacket`. The caller can immediately recycle the input. Obtain the exact
  original bytes and/or a typed field view with `mqttbytes_packet_get`.
- `mqttbytes_visit` borrows the input for one synchronous callback. Topic,
  payload, text and binary fields point into that input. Keep it immutable.
  All views expire on return. Copy anything needed later or call
  `mqttbytes_packet_new` inside the callback. Returning through an exception,
  panic or long jump is unsupported.

## Build, edit and encode

Start with a zero-initialized `MqttFields` or a snapshot from
`mqttbytes_packet_get`. Set `version`, `kind` and the
[fields for that packet](PARITY.md). Use byte lengths excluding any C string
terminator. For present empty credentials pass a non-NULL pointer and length
zero. Use the array counts when reading filters, properties and reason codes.
Each property array preserves duplicates where allowed and retains wire order.

- `mqttbytes_encoded_len` validates and reports the exact canonical length.
  `mqttbytes_encode` validates and writes directly into an initialized,
  non-overlapping output buffer. It leaves the entire buffer unchanged on
  validation or capacity failure and the suffix untouched on success.
  NULL with capacity zero is valid for a sizing probe.
- `mqttbytes_packet_new` builds an owned packet from the same fields.
  `mqttbytes_packet_set` replaces all fields after successful validation.
  Both copy their inputs. A snapshot can refer to the packet being replaced.
  On failure the old packet and its views remain valid. The original wire
  view preserves compact forms that re-encoding may normalize.
- Treat returned arrays and slices as read-only. Replace a snapshot's array
  pointer with your own array to edit its contents. Synchronize access so
  replacement and destruction are exclusive. A successful replacement or
  `mqttbytes_packet_free` invalidates every view into that handle. Free each
  owned handle once with this library. NULL is accepted by the destructor.

Every nonempty input range must cover initialized, aligned, readable elements
in a single live allocation through return. Output slots must be writable and
separate from input and each other. Supply an empty output slot to constructors.
The library cannot validate foreign addresses, stale handles or concurrent mutation.

## Limits and ABI

The binding requires the Rust standard library and its allocator. Owned packets
store a frame and metadata. Repeated fields can allocate temporary or retained
metadata even in the callback path. Each packet property list, Will property
list, filter list and reason list is capped separately at `MQTTBYTES_MAX_ITEMS`
(65,535). MQTT length-prefixed fields are limited to 65,535 bytes. PUBLISH
payloads are bounded by the remaining frame budget. Process allocator failure
can abort execution. Callers that need to limit builder output can check
`mqttbytes_encoded_len` before requesting ownership.

Check `mqttbytes_abi_version()` against `MQTTBYTES_ABI_VERSION` before using
the structs. Query `mqttbytes_capabilities()` with the `MQTTBYTES_CAP_*`
masks and ignore unknown bits. Within ABI 1 existing symbols, struct layouts,
status values and flag meanings are fixed. Additions use new symbols, constants
or separately named types. Incompatible changes require a new ABI version.
Rust types and discriminant layouts are private. MQTT numbers are wire values.

## Development

```sh
cargo test --manifest-path native-wrappers/Cargo.toml --locked -p mqttbytes-c-next
cargo bench --manifest-path native-wrappers/Cargo.toml --locked -p mqttbytes-c-next --bench publish
```

The benchmark reports median nanoseconds per operation over five batches for
32-byte and 64 KiB MQTT 5 PUBLISH payloads. It calls the C ABI in-process,
compares direct Rust encode/decode, and separates scoped visits from the
owned decode/get/free cycle. It does not measure networking or dynamic loading.
To regenerate the checked-in header after API changes, run the test command
with `MQTTBYTES_UPDATE_HEADER=1` and append `--test header`.

## Package verification

Until the first coordinated release containing the borrowed APIs, build from
this repository. The C manifest uses path dependencies during this period.
The released `mqttbytes-core-next` 0.35.0 lacks the required APIs.

Run `scripts/codec-c-package.sh verify-local` from the repository root with
current stable Cargo. It copies the four crates into a temporary workspace
and uses `cargo package --workspace --locked` to rebuild the archives through
Cargo's temporary registry. This leaves the checkout and public registry
unchanged. The Rust 1.89 build check is separate from this packaging test.

The stable and prerelease scripts record the selected codec versions in
the C manifest while preserving the binding's independent version. After
the coordinated crates are indexed, both scripts run the following check
before tagging. Run it again from a clean checkout before distributing the
C package.

```sh
cargo package --manifest-path native-wrappers/Cargo.toml --locked -p mqttbytes-c-next
```
