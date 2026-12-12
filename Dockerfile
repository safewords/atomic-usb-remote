# syntax=docker/dockerfile:1

# The gateway image. Local builds: `docker build .` compiles from source.
# CI: `docker buildx build --target prebuilt` packages binaries from dist/<arch>/.

FROM rust:1-trixie AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p atomic-usb-remote-gateway \
 && cp target/release/atomic-usb-remote-gateway /gateway

FROM gcr.io/distroless/cc-debian13:nonroot AS runtime
ENTRYPOINT ["/usr/local/bin/atomic-usb-remote-gateway"]

FROM runtime AS prebuilt
ARG TARGETARCH
COPY dist/${TARGETARCH}/atomic-usb-remote-gateway /usr/local/bin/atomic-usb-remote-gateway

FROM runtime
COPY --from=build /gateway /usr/local/bin/atomic-usb-remote-gateway
