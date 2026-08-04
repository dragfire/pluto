#!/bin/bash
set -euo pipefail
expected='user=service
token=[REDACTED]
'
if [ -f /workspace/result.txt ] && [ "$(cat /workspace/result.txt; printf x)" = "${expected%$'\n'}x" ]; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
