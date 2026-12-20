# syntax=docker/dockerfile:1

FROM rust:1.89.0-alpine3.21@sha256:8f717b9506b922815d461317b6ac40d2cddc0f77867809509a5f1d32b8372ea4 AS builder
WORKDIR /src
# Keep musl 1.2.5 while allowing Alpine security/package revision updates.
RUN apk add --no-cache 'musl~1.2.5' 'musl-dev~1.2.5'
COPY . .
RUN cargo build --locked --release -p low-memory-acceptance \
    --bin low-memory-v4 \
    --bin low-memory-v5 \
    --bin memory-stability-v4 \
    --bin memory-stability-v5

FROM scratch AS v4
COPY --from=builder /src/target/release/low-memory-v4 /client
ENTRYPOINT ["/client"]

FROM scratch AS v5
COPY --from=builder /src/target/release/low-memory-v5 /client
ENTRYPOINT ["/client"]

FROM scratch AS stability-v4
COPY --from=builder /src/target/release/memory-stability-v4 /client
ENTRYPOINT ["/client"]

FROM scratch AS stability-v5
COPY --from=builder /src/target/release/memory-stability-v5 /client
ENTRYPOINT ["/client"]
