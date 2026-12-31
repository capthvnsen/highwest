# Release image: only the highwest binary and its voice program on distroless, nothing else.
# Build with no network after the checks' fetch step has filled .cargo-home and
# scripts/build-voice.sh has made .voice:
#   docker build --network none -t highwest .
ARG RUST_IMAGE=rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082
ARG DISTROLESS_IMAGE=gcr.io/distroless/cc-debian12@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
FROM ${RUST_IMAGE} AS build
# scripts/prune-builds.sh finds this stage's leftovers by the label.
LABEL highwest.stage=build
WORKDIR /src
COPY .cargo-home/registry /fetched/registry
COPY scripts/verify-crates.sh /verify-crates.sh
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
COPY assets assets
# The workspace lists the signer, so cargo needs its manifest; it is not built here.
COPY dev/signer/Cargo.toml dev/signer/Cargo.toml
COPY dev/signer/src dev/signer/src
# Packs the relocation table: 320 KB smaller on amd64, same code. The image's glibc (2.36) is the oldest that reads it.
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-Wl,-z,pack-relative-relocs"
# Cargo never rechecks cached crates: check each against Cargo.lock into a fresh home first.
RUN /verify-crates.sh /fetched /cargo && CARGO_HOME=/cargo cargo build --release --locked --offline -p highwest && mkdir /empty

FROM ${DISTROLESS_IMAGE}
ARG TARGETARCH
COPY .voice/${TARGETARCH}/voice /voice
COPY --from=build /src/target/release/highwest /highwest
COPY --from=build --chown=65532:65532 /empty /data
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/highwest"]
