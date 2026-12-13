# Build Stage
FROM rust:1-alpine AS builder

RUN apk add --no-cache musl-dev

WORKDIR /app

ARG FERROS3_GIT_COMMIT=unknown
ARG FERROS3_GIT_DESCRIBE=unknown
ENV FERROS3_GIT_COMMIT=${FERROS3_GIT_COMMIT}
ENV FERROS3_GIT_DESCRIBE=${FERROS3_GIT_DESCRIBE}

COPY Cargo.toml build.rs ./
COPY src ./src

# Build the statically linked musl binary
RUN cargo build --release

# Runtime Stage
FROM scratch

LABEL org.opencontainers.image.source="https://github.com/mysamimi/ferros3" \
      org.opencontainers.image.description="A high-performance, minimalist S3-compatible proxy written in Rust." \
      org.opencontainers.image.licenses="MIT"

WORKDIR /app

COPY --from=builder /app/target/release/ferros3 /app/ferros3

EXPOSE 8080

ENTRYPOINT ["/app/ferros3"]
