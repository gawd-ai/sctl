#!/usr/bin/env bash
# Gate: a default build carries no vehicle reader (ADR-016 decision 1,
# TRD-13 3.1). `sctl help` lists no `obd` command and the binary holds none
# of the module's own strings.
#
# Usage: scripts/check-no-reader.sh [<sctl binary>]
#
# With no argument it builds the default x86_64 server in release (no
# features) and checks that. With one, it checks the binary given, which
# must be a default build: the feature build carries these strings.
set -euo pipefail

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)

# Strings only the reader holds: an error code its CLI answers and its
# help's usage line. If one stops being the reader's, this gate proves
# nothing, so it checks the source still holds each first.
READER_STRINGS=(no_car_answer "sctl obd probe")

for s in "${READER_STRINGS[@]}"; do
    if ! grep -rqF -- "$s" "$ROOT/server/src/obd"; then
        echo "the gate's string \"$s\" is no longer in server/src/obd: pick another" >&2
        exit 1
    fi
done

BIN=${1:-}
if [[ -z "$BIN" ]]; then
    cargo build --release -p sctl --manifest-path "$ROOT/Cargo.toml"
    BIN="$ROOT/target/release/sctl"
fi
if [[ ! -x "$BIN" ]]; then
    echo "no executable at $BIN" >&2
    exit 1
fi

fail=0
help_text=$("$BIN" help)
if grep -Eq '^[[:space:]]+obd[[:space:]]' <<<"$help_text"; then
    echo "\`sctl help\` lists obd: this build carries the reader" >&2
    fail=1
fi
for s in "${READER_STRINGS[@]}"; do
    if grep -aqF -- "$s" "$BIN"; then
        echo "the binary holds \"$s\": this build carries the reader" >&2
        fail=1
    fi
done
if [[ $fail -ne 0 ]]; then
    exit 1
fi
echo "no reader in $BIN: no obd line in its help, none of ${#READER_STRINGS[@]} reader strings in it"
