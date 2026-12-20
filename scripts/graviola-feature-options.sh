# Source this file from local Cargo feature sweeps.
set_graviola_feature_options() {
    local target_tree cpu_support reason=
    feature_options=(--exclude-all-features)
    graviola_enabled=true

    # Cargo lists a root for each configured target. The core manifest
    # selects rustls-graviola only on architectures the provider supports.
    target_tree=$(cargo tree --quiet --color never -p rumqttc-core-next \
        --no-default-features --features use-rustls-graviola \
        --edges normal --depth 1 --prefix depth --no-dedupe) || return
    if ! awk '
        /^0/ { targets++ }
        /^1rustls-graviola / { supported++ }
        END { exit !(targets > 0 && supported == targets) }
    ' <<< "$target_tree"; then
        reason="a configured Cargo target has an unsupported architecture"
    elif [[ "$1" == test ]]; then
        cpu_support=$(cargo test --quiet -p rumqttc-core-next \
            --no-default-features --features use-rustls-graviola \
            --example graviola_cpu_support) || return
        if ! grep -qx supported <<< "$cpu_support" || grep -qx unsupported <<< "$cpu_support"; then
            reason="required CPU instructions are unavailable"
        fi
    fi

    if [[ -n "$reason" ]]; then
        echo "Skipping Graviola: $reason." >&2
        feature_options+=(--exclude-features use-rustls-graviola)
        graviola_enabled=false
    fi
}
