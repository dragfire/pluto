#!/bin/bash
set -euo pipefail
if [ -f /app/result.txt ] \
  && printf 'mock-sidecar-ok\n' | cmp -s - /app/result.txt; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
