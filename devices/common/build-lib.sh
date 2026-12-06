#!/usr/bin/env bash

need_cmd() {
    local cmd=$1
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "missing required command: $cmd" >&2
        exit 1
    fi
}

repo_root_from() {
    local start=$1
    git -C "$start" rev-parse --show-toplevel 2>/dev/null
}

# A preset SCTL_BUILD_NUMBER wins, as in CI and rundev.sh: a hand build meant
# to match a release must not take the checkout's count, which any later
# commit moves.
build_number() {
    if [[ -n "${SCTL_BUILD_NUMBER:-}" ]]; then
        echo "$SCTL_BUILD_NUMBER"
    else
        git -C "$REPO_ROOT" rev-list --count HEAD 2>/dev/null || echo 0
    fi
}

ensure_rust_build_std() {
    need_cmd cargo
    need_cmd rustup
    if ! rustup toolchain list | grep -q '^nightly-'; then
        echo "nightly Rust toolchain is required for -Z build-std" >&2
        echo "install with: rustup toolchain install nightly" >&2
        exit 1
    fi
    # Query the nightly toolchain explicitly: the repo's rust-toolchain.toml
    # pins the default resolution to a stable release, which never carries
    # rust-src, so an unqualified query would always fail here.
    if ! rustup component list --installed --toolchain nightly | grep -q '^rust-src'; then
        echo "rust-src component is required for -Z build-std" >&2
        echo "install with: rustup component add rust-src --toolchain nightly" >&2
        exit 1
    fi
}

ensure_openwrt_sdk() {
    need_cmd curl
    need_cmd tar

    mkdir -p "$REPO_ROOT/.toolchains"

    local archive="$REPO_ROOT/.toolchains/$SDK_ARCHIVE"
    local sdk_dir="$REPO_ROOT/.toolchains/$SDK_DIR"

    if [[ ! -f "$archive" ]]; then
        echo "downloading OpenWrt SDK: $SDK_URL"
        curl -fL --progress-bar -o "$archive" "$SDK_URL"
    fi

    if [[ ! -d "$sdk_dir" ]]; then
        echo "extracting OpenWrt SDK: $SDK_DIR"
        tar -C "$REPO_ROOT/.toolchains" -xf "$archive"
    fi

    local linker="$sdk_dir/$TOOLCHAIN_REL/bin/$OPENWRT_TRIPLE-gcc"
    if [[ ! -x "$linker" ]]; then
        echo "missing OpenWrt linker: $linker" >&2
        exit 1
    fi
}

setup_openwrt_target_env() {
    local sdk_dir="$REPO_ROOT/.toolchains/$SDK_DIR"
    local toolchain="$sdk_dir/$TOOLCHAIN_REL"
    local linker="$toolchain/bin/$OPENWRT_TRIPLE-gcc"

    export STAGING_DIR="$sdk_dir/staging_dir"
    export PATH="$toolchain/bin:$PATH"
    export SCTL_BUILD_NUMBER
    SCTL_BUILD_NUMBER=$(build_number)
    if [[ "${OPENWRT_LINK_MODE:-dynamic}" == "dynamic" ]]; then
        export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=-crt-static"
    else
        export RUSTFLAGS="${RUSTFLAGS:-}"
    fi

    local env_target
    env_target=$(printf '%s' "$RUST_TARGET" | tr '[:lower:]-' '[:upper:]_')
    export "CARGO_TARGET_${env_target}_LINKER=$linker"
    export "CC_${RUST_TARGET//-/_}=$linker"
    export "AR_${RUST_TARGET//-/_}=$toolchain/bin/$OPENWRT_TRIPLE-ar"
}

# build_cargo_release_build_std <manifest> [features]: the crate at
# <manifest>, with --features only when features are given (the server's
# `obd` on the builds that carry the vehicle reader, ADR-016 decision 1).
build_cargo_release_build_std() {
    local manifest=$1
    local features=${2:-}
    local feature_args=()
    if [[ -n "$features" ]]; then
        feature_args=(--features "$features")
    fi
    echo "building $(dirname "$manifest") for $RUST_TARGET${features:+ with features $features}"
    # panic_unwind must match the workspace profile's panic strategy
    # (default "unwind"); listing panic_abort here with an unwind profile
    # fails to link std's unwinder.
    cargo +nightly build -Z build-std=std,panic_unwind \
        --manifest-path "$manifest" \
        --release \
        --target "$RUST_TARGET" \
        ${feature_args[@]+"${feature_args[@]}"}
}

copy_and_gzip() {
    local src=$1
    local dst=$2
    local gz=$3

    install -m 0755 "$src" "$dst"
    # -n: no name and no time in the header, so a file whose bytes did not
    # change gzips to the same bytes, and a unit does not fetch it again.
    gzip -9 -n -c "$dst" > "$gz"
}

print_artifact_sizes() {
    local file
    for file in "$@"; do
        if [[ -f "$file" ]]; then
            printf '%10s  %s\n' "$(wc -c < "$file")" "${file#$REPO_ROOT/}"
        fi
    done
}
