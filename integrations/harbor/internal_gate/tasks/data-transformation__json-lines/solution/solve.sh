#!/bin/bash
set -euo pipefail
printf %s '{"id":1,"name":"alpha"}
{"id":2,"name":"beta"}
' > /workspace/result.txt
