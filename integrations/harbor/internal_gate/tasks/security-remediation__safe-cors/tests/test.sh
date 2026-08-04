#!/bin/bash
set -euo pipefail
expected=YWxsb3dfb3JpZ2luPWh0dHBzOi8vY29uc29sZS5leGFtcGxlLnRlc3QK
if [ -f /app/result.txt ] && printf %s "$expected" | base64 -d | cmp -s - /app/result.txt; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
