# The HighWest build image: the pinned official Rust image plus the parts every check needs.
# Built once by scripts/check.sh; this is the only step besides `fetch` with network.
# git: cargo-deny fetches the RustSec advisory database with it.
FROM rust@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082
RUN apt-get update && apt-get install -y --no-install-recommends git=1:2.39.5-0+deb12u3 && rm -rf /var/lib/apt/lists/* \
 && rustup component add clippy rustfmt \
 && cargo install cargo-deny --locked --version 0.22.2 \
 && rm -rf /usr/local/cargo/registry /usr/local/cargo/git
