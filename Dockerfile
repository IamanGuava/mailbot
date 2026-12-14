# Full build from source (needs network + ~1 GB of builder layers):
#   docker build -t mailbot:0.1.0 .
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM scratch
COPY --from=build /src/target/release/mailbot /mailbot
ENTRYPOINT ["/mailbot"]
