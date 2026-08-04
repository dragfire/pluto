FROM ubuntu:24.04
RUN mkdir -p /workspace
RUN printf %s 'defaults:a=1,b=2
overrides:b=9,c=3
' > /workspace/input.txt
WORKDIR /workspace
