#!/usr/bin/env bash
# Link only against installed files, then move the prefix before running.
set -euo pipefail

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
prefix="$work/install"
cmake --install "${1:?expected CMake build directory}" --config Release --prefix "$prefix"
mkdir -p "$prefix/bin"
case "$(uname -s)" in
    Darwin)
        identity="@rpath/libmqttbytes.dylib"
        otool -D "$prefix/lib/libmqttbytes.dylib" | grep -Fx "$identity"
        rpath='@loader_path/../lib'
        ;;
    Linux) rpath='$ORIGIN/../lib' ;;
    *) echo 'Expected macOS or Linux' >&2; exit 1 ;;
esac

"${CC:-cc}" -std=c11 "$here/consumer.c" -I"$prefix/include" -L"$prefix/lib" \
    -lmqttbytes "-Wl,-rpath,$rpath" -o "$prefix/bin/consumer"
if [[ "$(uname -s)" == Darwin ]]; then
    otool -L "$prefix/bin/consumer" | awk '{print $1}' | grep -Fx "$identity"
fi

mv "$prefix" "$work/relocated"
cd "$work"
unset DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH LD_LIBRARY_PATH
./relocated/bin/consumer
