#!/bin/bash
set -euo pipefail
expected=eyJpZCI6MSwibmFtZSI6ImFscGhhIn0KeyJpZCI6MiwibmFtZSI6ImJldGEifQo=
if [ -f /app/result.txt ] && printf %s "$expected" | base64 -d | cmp -s - /app/result.txt; then
  echo 1 > /logs/verifier/reward.txt
else
  echo 0 > /logs/verifier/reward.txt
fi
