FROM rust:1.100-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends clang && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/rustcrawl /usr/local/bin/rustcrawl
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["rustcrawl"]
CMD ["serve", "--bind", "0.0.0.0:8080"]
