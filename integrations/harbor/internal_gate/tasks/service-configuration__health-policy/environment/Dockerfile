FROM ubuntu:24.04
RUN mkdir -p /workspace
RUN printf %s 'interval=30s
timeout=5s
retries=2
' > /workspace/input.txt
WORKDIR /workspace
