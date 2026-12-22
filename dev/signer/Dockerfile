# Test only: the local sign-in stand-in. Build from the repository root with no network:
#   docker build --network none -f dev/signer/Dockerfile -t highwest-dev-signer .
FROM rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082 AS build
LABEL highwest.stage=build
WORKDIR /src
COPY .cargo-home/registry /fetched/registry
COPY scripts/verify-crates.sh /verify-crates.sh
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
COPY assets assets
COPY dev/signer dev/signer
# Cargo never rechecks cached crates: check each against Cargo.lock into a fresh home first.
RUN /verify-crates.sh /fetched /cargo && CARGO_HOME=/cargo cargo build --release --locked --offline -p dev-signer

FROM gcr.io/distroless/cc-debian12@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /src/target/release/dev-signer /dev-signer
USER 65532:65532
ENTRYPOINT ["/dev-signer"]
