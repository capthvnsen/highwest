# Builds and tests the `voice` program: the pinned Rust image for its Debian, which matches the
# release image's C library, plus Clang and the pinned Blood compiler.
FROM rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang-16 curl git lld-16 && rm -rf /var/lib/apt/lists/* \
 && ln -s /usr/bin/clang-16 /usr/local/bin/clang && ln -s /usr/bin/ld.lld-16 /usr/local/bin/ld.lld
RUN case "$TARGETARCH" in \
      amd64) name=linux-x86_64 sum=9b79537d6096747979ea1d63d92a14aacd4a041ab8e1b4c6e8e74329ab421083 ;; \
      arm64) name=linux-arm64 sum=7d89c373b932ae318c022644e7101fa9a2cd792ff293e76012c19abcc5b51025 ;; \
      *) exit 1 ;; \
    esac \
 && curl -fsSL -o /tmp/blood.tar.gz "https://github.com/anomalyco/blood/releases/download/v0.0.29/blood-0.0.29-$name.tar.gz" \
 && echo "$sum  /tmp/blood.tar.gz" | sha256sum --strict --quiet -c - \
 && mkdir /opt/blood && tar -xzf /tmp/blood.tar.gz -C /opt/blood && rm /tmp/blood.tar.gz
ENV PATH=/opt/blood:$PATH
# The packages the lock names, for a build without network by any user.
COPY package.blood package.lock /tmp/voice/
RUN cd /tmp/voice && HOME=/packages blood pkg fetch && rm -r /tmp/voice && chmod -R a+rX /packages
