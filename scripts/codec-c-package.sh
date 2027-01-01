#!/usr/bin/env bash
# The C binding has its own package version. Only its three dependency
# requirements follow the coordinated Rust release.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."

binding=native-wrappers/codec-c
codecs=(mqttbytes-core mqttbytes-v4 mqttbytes-v5)

set_codec_requirements() {
    local version="$1" crate manifest
    for crate in "${codecs[@]}"; do
        grep -Fxq "version = \"$version\"" "$crate/Cargo.toml" || {
            echo "Expected $crate version $version" >&2
            return 1
        }
    done
    manifest="$(VERSION="$version" perl -0p -e '
        my $requirement = qq(version = "$ENV{VERSION}", );
        s/^(mqttbytes-(?:core|v4|v5)-next = \{ path = "[^"]+", )(?:version = "[^"]+", )?/${1}$requirement/mg
            == 3 or die "expected three codec dependency requirements\n";
    ' "$binding/Cargo.toml")"
    printf '%s\n' "$manifest" > "$binding/Cargo.toml"
}

verify_local_package() {
    # Cargo stages packages in a temporary registry when packaging multiple
    # members together. Combine just the four crates from the two workspaces.
    local version license crate
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    mkdir "$work/native-wrappers"
    cp -R "${codecs[@]}" "$work/"
    cp -R "$binding" "$work/native-wrappers/"
    {
        printf '[workspace]\nmembers = ["mqttbytes-*", "%s"]\nresolver = "3"\n\n' "$binding"
        sed -n '/^\[workspace.package\]/,/^$/p' Cargo.toml
    } > "$work/Cargo.toml"
    # The two workspaces share inherited metadata except for the license.
    license="$(grep '^license = ' native-wrappers/Cargo.toml)"
    LICENSE="$license" perl -pi -e 's/^license\.workspace = true$/$ENV{LICENSE}/' "$work/$binding/Cargo.toml"
    cd "$work"
    version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' mqttbytes-core/Cargo.toml)"
    if ! grep -q '^mqttbytes-.*-next = .*version =' "$binding/Cargo.toml"; then
        set_codec_requirements "$version"
    fi
    for crate in "${codecs[@]}"; do
        grep -F "$crate-next = " "$binding/Cargo.toml" | grep -Fq "version = \"$version\"" || {
            echo "Stale dependency on $crate-next, expected $version" >&2
            exit 1
        }
    done
    export CARGO_TARGET_DIR="$work/target"
    cargo generate-lockfile
    cargo package --workspace --locked
}

case "${1:-}" in
    prepare) set_codec_requirements "${2:?expected coordinated release version}" ;;
    verify-local) verify_local_package ;;
    *) echo "Usage: $0 prepare VERSION | verify-local" >&2; exit 1 ;;
esac
