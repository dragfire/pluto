FROM ubuntu:24.04
RUN mkdir -p /app
RUN printf %s bGlzdGVuPTEyNy4wLjAuMTo4MDAwCg== | base64 -d > /app/input.txt
WORKDIR /app
