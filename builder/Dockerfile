# NokOS builder: pinned toolchain and image-assembly tools (docs/plan.md §8, WBS 0.2).
# Bump the digest and rust-toolchain.toml together.

# e2fsprogs for the STATE partition (ADR-014): mke2fs, e2fsck and resize2fs as
# static musl programs for the architecture of this image, from a pinned source.
# They are GPL-2 and go into the OS image, so the source tarball and the notices
# are kept next to them in /opt/e2fsprogs/src.
FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS e2fsprogs
ARG E2FSPROGS_VERSION=1.47.4
ARG E2FSPROGS_SHA256=fd5bf388cbdbe006a3d3b318d983b2948382440acc85a87f1e7d108653e8db0b
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl make musl-tools xz-utils \
    && rm -rf /var/lib/apt/lists/*
RUN set -eu; \
    name="e2fsprogs-${E2FSPROGS_VERSION}"; \
    curl -fsSLo "/tmp/$name.tar.xz" \
        "https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v${E2FSPROGS_VERSION}/$name.tar.xz"; \
    echo "${E2FSPROGS_SHA256}  /tmp/$name.tar.xz" | sha256sum -c -; \
    tar -xJf "/tmp/$name.tar.xz" -C /tmp; \
    cd "/tmp/$name"; \
    # musl-gcc sees only the musl headers; the kernel headers come from Debian.
    mkdir /tmp/kernel-headers; \
    ln -s /usr/include/linux /usr/include/asm-generic /tmp/kernel-headers/; \
    ln -s "/usr/include/$(gcc -dumpmachine)/asm" /tmp/kernel-headers/asm; \
    ./configure CC=musl-gcc CFLAGS="-O2 -I/tmp/kernel-headers" LDFLAGS=-static \
        --disable-nls --disable-fuse2fs --disable-debugfs --disable-imager \
        --disable-defrag --disable-uuidd --disable-e2initrd-helper \
        --without-libarchive; \
    make -j"$(nproc)"; \
    out="/opt/e2fsprogs/$(uname -m)"; \
    mkdir -p "$out" /opt/e2fsprogs/src; \
    install -m 0755 -s misc/mke2fs e2fsck/e2fsck resize/resize2fs "$out/"; \
    # NOTICE holds the GPL-2 and LGPL-2 texts; libuuid has its own license.
    cp "/tmp/$name.tar.xz" NOTICE /opt/e2fsprogs/src/; \
    cp lib/uuid/COPYING /opt/e2fsprogs/src/uuid-COPYING; \
    rm -rf "/tmp/$name" "/tmp/$name.tar.xz" /tmp/kernel-headers

# UEFI firmware for disk boots in VM tests (ADR-015); never part of the OS
# image. A pinned Debian package (hash from the signed Debian index), so the
# tests do not depend on the OVMF of the host or of the apt mirror of the day.
# deb.debian.org drops old versions, so snapshot.debian.org is the fallback.
FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS ovmf
ARG OVMF_VERSION=2025.02-8+deb13u1
ARG OVMF_SHA256=78e0d54df11fc77406cb7a0bc9a39e5bca6d1cbe06556b91d9a73491c52decdf
ARG OVMF_SNAPSHOT=20260104T203950Z
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN set -eu; \
    deb="ovmf_${OVMF_VERSION}_all.deb"; \
    curl -fsSLo /tmp/ovmf.deb "https://deb.debian.org/debian/pool/main/e/edk2/$deb" \
      || curl -fsSLo /tmp/ovmf.deb \
        "https://snapshot.debian.org/archive/debian/${OVMF_SNAPSHOT}/pool/main/e/edk2/$deb"; \
    echo "${OVMF_SHA256}  /tmp/ovmf.deb" | sha256sum -c -; \
    dpkg-deb -x /tmp/ovmf.deb /tmp/ovmf; \
    mkdir -p /opt/ovmf; \
    cp /tmp/ovmf/usr/share/OVMF/OVMF_CODE_4M.fd /tmp/ovmf/usr/share/OVMF/OVMF_VARS_4M.fd \
        /tmp/ovmf/usr/share/doc/ovmf/copyright /opt/ovmf/; \
    echo "$OVMF_VERSION" > /opt/ovmf/VERSION; \
    rm -rf /tmp/ovmf /tmp/ovmf.deb

FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS builder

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

COPY --from=e2fsprogs /opt/e2fsprogs /opt/e2fsprogs
COPY --from=ovmf /opt/ovmf /opt/ovmf

WORKDIR /src

# Fuzzing only (WBS 2.7, #77): the builder plus the pinned nightly of
# fuzz/rust-toolchain.toml and cargo-fuzz. `cargo xtask builder image --fuzz`
# builds it; the builder image above has no nightly.
FROM builder AS fuzz
COPY fuzz/rust-toolchain.toml /tmp/toolchain/rust-toolchain.toml
RUN cd /tmp/toolchain && rustup toolchain install \
    && rustup show && rm -rf /tmp/toolchain

ARG CARGO_FUZZ_VERSION=0.13.2
RUN cargo install --locked cargo-fuzz@${CARGO_FUZZ_VERSION} \
    && rm -rf ${CARGO_HOME}/registry
