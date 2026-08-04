#!/bin/bash
set -euo pipefail
expected='allow_origin=https://console.example.test
'
if [ -f /workspace/result.txt ] && [ "$(cat /workspace/result.txt; printf x)" = "${expected%$'\n'}x" ]; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
