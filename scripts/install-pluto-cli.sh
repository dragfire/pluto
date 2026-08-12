#!/usr/bin/env bash

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/.." && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
    printf '%s\n' 'error: cargo is not installed or is not available in PATH' >&2
    exit 1
fi

cargo install \
    --path "$repo_root/pluto-cli" \
    --bin pluto \
    --locked \
    --force \
    "$@"

printf '\nInstalled pluto.\n'
printf 'Run it with: pluto\n'

cargo_bin_dir="${CARGO_HOME:-$HOME/.cargo}/bin"
case ":${PATH:-}:" in
    *":$cargo_bin_dir:"*) ;;
    *)
        printf 'warning: %s is not currently in PATH\n' "$cargo_bin_dir" >&2
        printf 'Add it with: export PATH="%s:$PATH"\n' "$cargo_bin_dir" >&2
        ;;
esac
