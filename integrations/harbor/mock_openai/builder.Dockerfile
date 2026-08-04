FROM rust:alpine@sha256:3c38f3f82c2f3d73da3b38e18d279393a04cb43ddded0e35088a8c3324d40900 AS build

RUN apk add --no-cache build-base musl-dev
RUN rustup target add x86_64-unknown-linux-musl
WORKDIR /workspace
COPY Cargo.toml Cargo.lock ./
COPY repomap/ repomap/
COPY pluto-engine/ pluto-engine/
COPY pluto-cli/ pluto-cli/
ARG SOURCE_COMMIT
ENV SOURCE_DATE_EPOCH=0
ENV RUSTFLAGS="--remap-path-prefix=/workspace=/workspace -C link-arg=-Wl,--build-id=none"
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/workspace/target \
    cargo build --locked --release --target x86_64-unknown-linux-musl \
      -p pluto-cli --bin pluto-cli \
    && install -Dm0555 \
      target/x86_64-unknown-linux-musl/release/pluto-cli /out/pluto \
    && sha256sum /out/pluto > /out/pluto.sha256 \
    && printf '%s\n' \
      "source_commit=${SOURCE_COMMIT}" \
      "target=x86_64-unknown-linux-musl" \
      "rustc=$(rustc --version)" \
      "cargo=$(cargo --version)" > /out/build-metadata.txt

FROM scratch AS export
COPY --from=build /out/ /
