# 테스트 클러스터 (WBS 0.7, 3.10)

`cargo xtask cluster`가 쓰는 템플릿입니다. `@@이름@@` 자리는 xtask가 채웁니다.

| 파일 | 용도 |
|---|---|
| `node-setup.sh` | Ubuntu VM 안에서 cloud-init이 실행. containerd, kubeadm 설치 후 `kubeadm init`(컨트롤 플레인: NokOS 워커용 masquerade, flannel 적용) 또는 `kubeadm join`(Ubuntu 워커) |
| `kubeadm-init.yaml` | 컨트롤 플레인 kubeadm 설정. kube-proxy nftables 모드 |
| `kubeadm-join.yaml` | Ubuntu 워커 kubeadm 설정 (CA 해시로 컨트롤 플레인 검증) |
| `network-config.yaml` | Ubuntu 노드의 cloud-init 네트워크 설정: NAT NIC(DHCP) + 클러스터 NIC(고정 IP) |
| `flannel.yaml` | flannel v0.28.11 릴리스의 `kube-flannel.yml`. 바꾼 곳은 파일 머리에 적음(nftables, `--iface`) |
| `smoke.yaml` | `cluster smoke`가 적용하는 확인용 워크로드 (서비스 DNS + Pod 간 통신) |

기본 워커는 NokOS입니다. NokOS 워커의 머신 설정(`hostname`, 고정 IP, `cluster:`)은 템플릿 없이 `xtask/src/cluster.rs`가 만듭니다. `--worker-os ubuntu`는 비교 기준(계획서 3장의 Ubuntu + kubeadm + containerd)과 같은 Ubuntu 워커를 띄웁니다(#94 결정 6).
