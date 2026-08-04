#!/bin/bash
set -euo pipefail
expected='a,10
c,-2
'
if [ -f /workspace/result.txt ] && [ "$(cat /workspace/result.txt; printf x)" = "${expected%$'\n'}x" ]; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
