#!/bin/bash
set -euo pipefail
expected=SE9TVD1sb2NhbGhvc3QKUE9SVD04MDgwCg==
if [ -f /app/result.txt ] && printf %s "$expected" | base64 -d | cmp -s - /app/result.txt; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
