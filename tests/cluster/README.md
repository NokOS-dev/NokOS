# 테스트 클러스터 (WBS 0.7)

`cargo xtask cluster`가 쓰는 템플릿입니다. `@@이름@@` 자리는 xtask가 채웁니다.

| 파일 | 용도 |
|---|---|
| `node-setup.sh` | VM 안에서 cloud-init이 실행. containerd, kubeadm 설치 후 `kubeadm init`(컨트롤 플레인, Cilium 설치) 또는 `kubeadm join`(워커) |
| `kubeadm-init.yaml` | 컨트롤 플레인 kubeadm 설정 |
| `kubeadm-join.yaml` | 워커 kubeadm 설정 (CA 해시로 컨트롤 플레인 검증) |
| `network-config.yaml` | cloud-init 네트워크 설정: NAT NIC(DHCP) + 클러스터 NIC(고정 IP) |
| `smoke.yaml` | `cluster smoke`가 적용하는 확인용 워크로드 (서비스 DNS + Pod 간 통신) |

지금 워커는 비교 기준(계획서 3장의 Ubuntu + kubeadm + containerd)과 같은 Ubuntu 노드입니다. NokOS 워커는 Phase 3에서 추가됩니다.
