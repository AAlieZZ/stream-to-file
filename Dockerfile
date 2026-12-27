FROM docker.io/library/rust:1.100 as builder
WORKDIR /usr/src/stream-to-file
COPY . .
RUN cargo install --path .

FROM docker.io/library/debian:trixie-slim
RUN apt-get update && rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/local/cargo/bin/stream-to-file /usr/local/bin/stream-to-file
CMD ["stream-to-file"]
