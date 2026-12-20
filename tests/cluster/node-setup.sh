#!/bin/bash
# Runs once inside each test-cluster VM (cloud-init runcmd). Rendered by `cargo xtask cluster up`.
set -euxo pipefail

# cloud-init runcmd runs without HOME; kubectl wants it for its cache.
export HOME=/root

ROLE="@@ROLE@@"
STATE=/var/lib/nok-cluster
mkdir -p "${STATE}"
trap 'touch "${STATE}/failed"' ERR
exec > >(tee -a /var/log/nok-node-setup.log) 2>&1

# kubeadm and flannel need the node's address on the cluster card. netplan may
# not have applied it yet (or a rename failed); try once more, then give up.
ip -br addr
for attempt in $(seq 1 30); do
    if ip -4 -o addr show dev cluster0 | grep -qF " @@NODE_IP@@/"; then
        break
    fi
    if [ "${attempt}" = 10 ]; then
        netplan apply
    fi
    sleep 2
done
ip -4 -o addr show dev cluster0 | grep -F " @@NODE_IP@@/"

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
apt-get install -y -q containerd ca-certificates curl gpg conntrack nftables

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
    # NokOS workers have only the cluster card: the control plane is their
    # gateway to the internet (image pulls, time), through its NAT card,
    # whatever that card is called.
    nft -f - <<'NFT'
table ip nok-gateway {
    chain postrouting {
        type nat hook postrouting priority srcnat; policy accept;
        ip saddr @@SUBNET@@.0/24 oifname != "cluster0" ip daddr != { @@SUBNET@@.0/24, 10.244.0.0/16, 10.96.0.0/12 } masquerade
    }
}
NFT

    kubeadm init --config /etc/nok-cluster/kubeadm.yaml
    install -d -o nok -g nok /home/nok/.kube
    install -o nok -g nok -m 0600 /etc/kubernetes/admin.conf /home/nok/.kube/config

    # flannel as the CNI (#94 decisions 4 and 6), from tests/cluster/flannel.yaml.
    kubectl --kubeconfig /etc/kubernetes/admin.conf apply -f /etc/nok-cluster/flannel.yaml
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
