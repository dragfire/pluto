#!/usr/bin/env bash

set -euo pipefail

version="$(cargo metadata --locked --no-deps --format-version 1 --manifest-path Cargo.toml \
  | python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "pluto-cli"))')"

if [[ "$GITHUB_EVENT_NAME" == push && "$GITHUB_REF_TYPE" == tag && "$GITHUB_REF_NAME" != "v$version" ]]; then
  printf 'error: release tag %s does not match pluto-cli version v%s\n' "$GITHUB_REF_NAME" "$version" >&2
  exit 1
fi

printf 'version=%s\n' "$version" >> "$GITHUB_OUTPUT"
