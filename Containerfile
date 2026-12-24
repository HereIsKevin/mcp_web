FROM docker.io/library/rust:alpine AS builder
WORKDIR /mcp_web/
COPY ./Cargo.toml ./Cargo.lock ./
COPY ./src/ ./src/
RUN cargo build --release

FROM docker.io/library/alpine:latest
COPY --from=builder /mcp_web/target/release/mcp_web /mcp_web
CMD ["/mcp_web"]
