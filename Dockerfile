# Throwaway: builds the whole test copy from the checkout, with network. Not for release.
FROM rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082 AS voice
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang-16 curl git lld-16 && rm -rf /var/lib/apt/lists/* \
 && ln -s /usr/bin/clang-16 /usr/local/bin/clang && ln -s /usr/bin/ld.lld-16 /usr/local/bin/ld.lld
RUN case "$(dpkg --print-architecture)" in \
      amd64) name=linux-x86_64 sum=9b79537d6096747979ea1d63d92a14aacd4a041ab8e1b4c6e8e74329ab421083 ;; \
      arm64) name=linux-arm64 sum=7d89c373b932ae318c022644e7101fa9a2cd792ff293e76012c19abcc5b51025 ;; \
      *) exit 1 ;; \
    esac \
 && curl -fsSL -o /tmp/blood.tar.gz "https://github.com/anomalyco/blood/releases/download/v0.0.29/blood-0.0.29-$name.tar.gz" \
 && echo "$sum  /tmp/blood.tar.gz" | sha256sum --strict --quiet -c - \
 && mkdir /opt/blood && tar -xzf /tmp/blood.tar.gz -C /opt/blood && rm /tmp/blood.tar.gz
ENV PATH=/opt/blood:$PATH
COPY voice /tmp/voice
RUN cd /tmp/voice && export HOME=/tmp BLOOD_CPU=generic && blood pkg fetch && blood --frozen build -o /voice

FROM rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY migrations migrations
COPY assets assets
# The workspace lists the signer, so cargo needs its manifest; it is not built here.
COPY dev/signer/Cargo.toml dev/signer/Cargo.toml
COPY dev/signer/src dev/signer/src
# Packs the relocation table: 320 KB smaller on amd64, same code. The image's glibc (2.36) is the oldest that reads it.
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-Wl,-z,pack-relative-relocs"
RUN cargo build --release --locked -p highwest && mkdir /empty

FROM debian:bookworm-slim
COPY --from=voice /voice /voice
COPY --from=build /src/target/release/highwest /highwest
COPY --from=build --chown=65532:65532 /empty /data
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/highwest"]
