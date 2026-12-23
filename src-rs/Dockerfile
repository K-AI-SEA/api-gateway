# The Rust gateway. Build context is this directory: docker build -t api-gateway-rs src-rs
FROM rust:1.100.1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY tests/ tests/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    cargo build --release --locked --bin api-gateway

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/api-gateway /app/api-gateway
# The same user as the .NET image, so mounted files stay readable after a swap.
USER 1654
ENV ASPNETCORE_HTTP_PORTS=8080
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/app/api-gateway", "--healthcheck"]
ENTRYPOINT ["/app/api-gateway"]
