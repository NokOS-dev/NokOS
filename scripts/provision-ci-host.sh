#!/usr/bin/env bash
# Provision the NokOS build/CI host (nokos-ci) for a GitHub Actions self-hosted runner.
#
# Target: Ubuntu Server 26.04 x86_64 with nested KVM (/dev/kvm).
# Run as root on the server:  sudo bash scripts/provision-ci-host.sh
# Safe to run repeatedly: every step checks the current state first.
#
# What it does
#   1. Installs build packages (docs/plan.md §8): kernel build, image assembly
#      (erofs, dm-verity, UKI, GPT), QEMU/OVMF/swtpm, cloud-init seed tools.
#   2. Installs Docker (Ubuntu's docker.io package) and enables the daemon.
#   3. Creates the unprivileged `runner` user in the kvm and docker groups.
#   4. Installs rustup for `runner` (toolchains come from rust-toolchain.toml).
#   5. Creates the runner and cache directories and checks /dev/kvm access.
#
# It does NOT download or register the GitHub Actions runner; that needs a
# registration token. See docs/ci-runner-security.md.

set -euo pipefail

RUNNER_USER="${RUNNER_USER:-runner}"
RUNNER_HOME="/home/${RUNNER_USER}"
EXPECTED_HOSTNAME="nokos-ci"

PACKAGES=(
    # base
    ca-certificates curl git jq gnupg openssh-client openssl sudo
    build-essential pkg-config
    # kernel build (DEBUG_INFO_BTF needs pahole from dwarves)
    bc bison flex libelf-dev libssl-dev cpio xz-utils zstd dwarves
    # static userland
    musl-tools
    # image assembly: erofs, dm-verity, ESP/GPT, UKI and Secure Boot signing
    erofs-utils cryptsetup-bin dosfstools fdisk mtools systemd-ukify sbsigntool
    # virtualization: QEMU, UEFI firmware, virtual TPM, cloud-init seed ISO
    qemu-system-x86 qemu-utils ovmf swtpm swtpm-tools cloud-image-utils
    # container builds
    docker.io docker-buildx
    # script linting
    shellcheck
)

log()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

check_host() {
    [[ ${EUID} -eq 0 ]] || die "run as root (sudo bash $0)"
    # shellcheck source=/dev/null
    . /etc/os-release
    [[ ${ID} == ubuntu ]] || die "expected Ubuntu, found ${ID}"
    [[ ${VERSION_ID} == 26.04 ]] || warn "tested on Ubuntu 26.04, found ${VERSION_ID}"
    [[ $(uname -m) == x86_64 ]] || die "expected x86_64, found $(uname -m)"
    [[ $(hostname) == "${EXPECTED_HOSTNAME}" ]] || warn "hostname is $(hostname), expected ${EXPECTED_HOSTNAME}"
    [[ -c /dev/kvm ]] || die "/dev/kvm not found: enable nested virtualization (Proxmox CPU type 'host')"
}

install_packages() {
    local missing=()
    for pkg in "${PACKAGES[@]}"; do
        dpkg-query -W -f='${Status}' "${pkg}" 2>/dev/null | grep -q "install ok installed" \
            || missing+=("${pkg}")
    done
    if ((${#missing[@]} == 0)); then
        log "packages: all ${#PACKAGES[@]} already installed"
        return
    fi
    log "packages: installing ${missing[*]}"
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    apt-get install -y -q --no-install-recommends "${missing[@]}"
}

setup_docker() {
    log "docker: enabling daemon"
    systemctl enable --now docker.service >/dev/null
    # Rotate container logs so CI runs don't fill the disk.
    local conf=/etc/docker/daemon.json
    if [[ ! -f ${conf} ]]; then
        log "docker: writing ${conf} (log rotation)"
        cat >"${conf}" <<'EOF'
{
  "log-driver": "json-file",
  "log-opts": { "max-size": "50m", "max-file": "3" }
}
EOF
        systemctl restart docker.service
    else
        log "docker: ${conf} exists, leaving it unchanged"
    fi
}

setup_runner_user() {
    if id "${RUNNER_USER}" >/dev/null 2>&1; then
        log "user: ${RUNNER_USER} exists"
    else
        log "user: creating ${RUNNER_USER}"
        useradd --create-home --home-dir "${RUNNER_HOME}" --shell /bin/bash "${RUNNER_USER}"
    fi
    # No password login; the runner service does not need one.
    passwd -l "${RUNNER_USER}" >/dev/null
    for group in kvm docker; do
        # kvm is normally created by udev; make sure it exists before usermod.
        getent group "${group}" >/dev/null || groupadd --system "${group}"
        if id -nG "${RUNNER_USER}" | tr ' ' '\n' | grep -qx "${group}"; then
            log "user: ${RUNNER_USER} already in ${group}"
        else
            log "user: adding ${RUNNER_USER} to ${group}"
            usermod -aG "${group}" "${RUNNER_USER}"
        fi
    done
    if id -nG "${RUNNER_USER}" | tr ' ' '\n' | grep -qxE 'sudo|admin|wheel'; then
        warn "${RUNNER_USER} is in an admin group; remove it (see docs/ci-runner-security.md)"
    fi
}

install_rustup() {
    local rustup="${RUNNER_HOME}/.cargo/bin/rustup"
    if [[ -x ${rustup} ]]; then
        log "rustup: already installed, updating rustup itself"
        sudo -u "${RUNNER_USER}" -H "${rustup}" self update || warn "rustup self update failed"
        return
    fi
    log "rustup: installing for ${RUNNER_USER} (no default toolchain; rust-toolchain.toml decides)"
    local tmp
    tmp=$(mktemp)
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o "${tmp}"
    chmod 0755 "${tmp}"
    sudo -u "${RUNNER_USER}" -H "${tmp}" -y --profile minimal --default-toolchain none --no-modify-path
    rm -f "${tmp}"
}

setup_dirs() {
    local d
    for d in "${RUNNER_HOME}/actions-runner" "${RUNNER_HOME}/.cache/nokos"; do
        install -d -o "${RUNNER_USER}" -g "${RUNNER_USER}" -m 0750 "${d}"
    done
    log "dirs: ${RUNNER_HOME}/actions-runner (runner install), ${RUNNER_HOME}/.cache/nokos (VM image cache)"
}

verify() {
    log "verify: checks as ${RUNNER_USER}"
    local ok=1
    # Group changes apply to new sessions; `sudo -u` starts one.
    if sudo -u "${RUNNER_USER}" test -r /dev/kvm -a -w /dev/kvm; then
        log "verify: /dev/kvm read/write OK"
    else
        warn "verify: ${RUNNER_USER} cannot open /dev/kvm (check: ls -l /dev/kvm)"; ok=0
    fi
    if sudo -u "${RUNNER_USER}" docker info >/dev/null 2>&1; then
        log "verify: docker OK"
    else
        warn "verify: ${RUNNER_USER} cannot reach docker"; ok=0
    fi
    if sudo -u "${RUNNER_USER}" -H "${RUNNER_HOME}/.cargo/bin/rustup" --version >/dev/null 2>&1; then
        log "verify: rustup OK"
    else
        warn "verify: rustup not runnable"; ok=0
    fi
    for bin in qemu-system-x86_64 qemu-img cloud-localds ssh-keygen openssl mkfs.erofs veritysetup ukify; do
        command -v "${bin}" >/dev/null || { warn "verify: ${bin} not found"; ok=0; }
    done
    log "verify: memory $(free -g | awk '/^Mem:/ {print $2}')G, disk free $(df -h --output=avail / | tail -1 | tr -d ' ')"
    if ((ok)); then
        log "done: host is ready for runner registration"
    else
        die "some checks failed"
    fi
}

main() {
    check_host
    install_packages
    setup_docker
    setup_runner_user
    install_rustup
    setup_dirs
    verify
}

# Allow sourcing for testing individual steps.
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
