# Build stage
FROM rust:1.100.0-bookworm AS builder

WORKDIR /app

# Download Tailwind CLI
RUN curl -sLO https://github.com/tailwindlabs/tailwindcss/releases/latest/download/tailwindcss-linux-x64 && \
    chmod +x tailwindcss-linux-x64 && \
    mv tailwindcss-linux-x64 tailwindcss

# Copy manifests
COPY Cargo.toml Cargo.lock ./

# Create dummy main.rs and lib.rs to build dependencies
RUN mkdir src && \
    echo "fn main() {}" > src/main.rs && \
    echo "" > src/lib.rs

# Build dependencies (this layer will be cached)
RUN cargo build --release && \
    rm -rf src target/release/federation target/release/federation.d target/release/deps/federation-* target/release/libfederation.* target/release/deps/libfederation-*

# Copy source code and Tailwind config
COPY src ./src
COPY migrations ./migrations
COPY styles ./styles
COPY tailwind.config.js ./
COPY askama.toml ./
COPY config ./config

# Build Tailwind CSS
RUN ./tailwindcss -i ./styles/input.css -o ./src/web/static/css/output.css --minify

# Build application. Touch the crate roots first: COPY keeps the checkout's
# mtimes, and when those are older than the dummy build above, cargo thinks
# the dummy binary is up to date and ships `fn main() {}` (federation 0.5.3
# exited 0 at start-up because of this).
RUN touch src/main.rs src/lib.rs && cargo build --release

# Fail the build if the dummy binary slipped through again.
RUN test "$(stat -c %s target/release/federation)" -gt 5000000

# Runtime stage
FROM debian:13.8-slim

# Install required runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create app user
RUN useradd -m -u 1000 app

# Create data directories
RUN mkdir -p /app/data/index && \
    chown -R app:app /app

WORKDIR /app

# Copy binary from builder
COPY --from=builder /app/target/release/federation /usr/local/bin/federation

# Copy migrations
COPY --from=builder /app/migrations /app/migrations

# Copy config (including feeds.yaml)
COPY --from=builder /app/config /app/config

# Copy static files (including compiled CSS)
COPY --from=builder /app/src/web/static /app/src/web/static

# Copy templates
COPY --from=builder /app/src/web/templates /app/src/web/templates

# Run as unprivileged user (uid 1000 matches the host deploy user,
# so files written to the bind-mounted /app/data stay owned by it)
USER app

# Expose port (default, can be overridden by env var)
EXPOSE 3100

# Health check
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:${PORT:-3100}/health || exit 1

# Run the binary
CMD ["federation", "serve"]
