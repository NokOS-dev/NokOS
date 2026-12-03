# NokOS builder: pinned toolchain and image-assembly tools (docs/plan.md §8, WBS 0.2).
# Bump the digest and rust-toolchain.toml together.
FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581

ENV DEBIAN_FRONTEND=noninteractive \
    CARGO_HOME=/usr/local/cargo \
    SOURCE_DATE_EPOCH=0

# Kernel build, image assembly (erofs, dm-verity, GPT, UKI) and VM tools.
RUN apt-get update && apt-get install -y --no-install-recommends \
        bc bison build-essential ca-certificates cpio curl dwarves flex git \
        libelf-dev libssl-dev xz-utils zstd \
        musl-tools protobuf-compiler \
        erofs-utils cryptsetup-bin dosfstools fdisk mtools \
        systemd-ukify sbsigntool \
        qemu-system-x86 qemu-system-arm qemu-utils ovmf swtpm \
    && rm -rf /var/lib/apt/lists/*

COPY rust-toolchain.toml /tmp/toolchain/rust-toolchain.toml
RUN cd /tmp/toolchain && rustup show active-toolchain || rustup toolchain install \
    && rustup show && rm -rf /tmp/toolchain

ARG CARGO_NEXTEST_VERSION=0.9.152
ARG CARGO_DENY_VERSION=0.22.2
RUN cargo install --locked cargo-nextest@${CARGO_NEXTEST_VERSION} cargo-deny@${CARGO_DENY_VERSION} \
    && rm -rf ${CARGO_HOME}/registry

WORKDIR /src
