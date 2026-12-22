FROM docker.io/library/rust:1.100.0-slim-trixie

# Build dependencies for the checksummed GNU grep 3.12 reference,
# plus tools the official suite and starter harness need.
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 ca-certificates curl make xz-utils gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add clippy

ARG GNU_VERSION=3.12
ARG GNU_SHA256=2649b27c0e90e632eadcd757be06c6e9a4f48d941de51e7c0f83ff76408a07b9
ARG GNU_TARBALL=grep-3.12.tar.xz
RUN curl -fsSL -o /tmp/gnu.tarball "https://ftpmirror.gnu.org/gnu/grep/grep-3.12.tar.xz" \
    && echo "${GNU_SHA256}  /tmp/gnu.tarball" | sha256sum -c \
    && mkdir /tmp/gb && tar -xJf /tmp/gnu.tarball -C /tmp/gb \
    && cd /tmp/gb/grep-3.12 && ./configure --prefix=/usr/local >/dev/null && make -j"$(nproc)" >/dev/null && make install >/dev/null \
    && /usr/local/bin/grep --version | head -n 1 \
    && cd / && rm -rf /tmp/gb /tmp/gnu.tarball

WORKDIR /work
