#!/bin/bash
# Runs once inside each test-cluster VM (cloud-init runcmd). Rendered by `cargo xtask cluster up`.
set -euxo pipefail

# cloud-init runcmd runs without HOME. `cilium install` (Helm cache) fails with
# "neither $XDG_CACHE_HOME nor $HOME are defined" when it is missing.
export HOME=/root

ROLE="@@ROLE@@"
STATE=/var/lib/nok-cluster
mkdir -p "${STATE}"
trap 'touch "${STATE}/failed"' ERR
exec > >(tee -a /var/log/nok-node-setup.log) 2>&1

# Kernel prerequisites for kubelet and CNI.
printf 'overlay\nbr_netfilter\n' >/etc/modules-load.d/k8s.conf
modprobe overlay
modprobe br_netfilter
cat >/etc/sysctl.d/90-k8s.conf <<'SYSCTL'
net.ipv4.ip_forward = 1
net.bridge.bridge-nf-call-iptables = 1
net.bridge.bridge-nf-call-ip6tables = 1
SYSCTL
sysctl --system >/dev/null
swapoff -a

export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -y -q containerd ca-certificates curl gpg conntrack

# containerd with the systemd cgroup driver (the VM's init is systemd).
mkdir -p /etc/containerd
containerd config default >/etc/containerd/config.toml
sed -i 's/SystemdCgroup = false/SystemdCgroup = true/' /etc/containerd/config.toml
grep -q 'SystemdCgroup = true' /etc/containerd/config.toml \
    || { echo "could not enable SystemdCgroup in containerd config" >&2; false; }
systemctl restart containerd
systemctl enable containerd

# Kubernetes packages, pinned.
install -d -m 0755 /etc/apt/keyrings
curl -fsSL "https://pkgs.k8s.io/core:/stable:/@@K8S_MINOR@@/deb/Release.key" \
    | gpg --dearmor --yes -o /etc/apt/keyrings/kubernetes-apt-keyring.gpg
echo "deb [signed-by=/etc/apt/keyrings/kubernetes-apt-keyring.gpg] https://pkgs.k8s.io/core:/stable:/@@K8S_MINOR@@/deb/ /" \
    >/etc/apt/sources.list.d/kubernetes.list
apt-get update -q
apt-get install -y -q kubelet=@@K8S_PKG@@ kubeadm=@@K8S_PKG@@ kubectl=@@K8S_PKG@@
apt-mark hold kubelet kubeadm kubectl
systemctl enable kubelet

case "${ROLE}" in
control-plane)
    kubeadm init --config /etc/nok-cluster/kubeadm.yaml
    install -d -o nok -g nok /home/nok/.kube
    install -o nok -g nok -m 0600 /etc/kubernetes/admin.conf /home/nok/.kube/config

    # Cilium CLI, pinned by hash, then Cilium as the CNI (docs/plan.md §2: 1st-phase CNI).
    curl -fsSL -o /tmp/cilium.tar.gz \
        "https://github.com/cilium/cilium-cli/releases/download/@@CILIUM_CLI_VERSION@@/cilium-linux-amd64.tar.gz"
    echo "@@CILIUM_CLI_SHA256@@  /tmp/cilium.tar.gz" | sha256sum -c -
    tar -xzf /tmp/cilium.tar.gz -C /usr/local/bin cilium
    KUBECONFIG=/etc/kubernetes/admin.conf cilium install \
        --version "@@CILIUM_VERSION@@" --set ipam.mode=kubernetes
    ;;
worker)
    # The control plane may still be installing; retry for up to ~30 minutes.
    for attempt in $(seq 1 120); do
        if kubeadm join --config /etc/nok-cluster/kubeadm.yaml; then
            break
        fi
        echo "join attempt ${attempt} failed, retrying"
        kubeadm reset -f >/dev/null 2>&1 || true
        sleep 15
    done
    test -f /etc/kubernetes/kubelet.conf
    ;;
*)
    echo "unknown role ${ROLE}" >&2
    false
    ;;
esac

touch "${STATE}/done"
