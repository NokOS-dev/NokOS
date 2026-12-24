# Rust 기반 쿠버네티스 네이티브 OS 개발 계획서 (가칭 NokOS)

Dec 1, 2026 · LeeHyoJun

> 원본: `Rust 기반 쿠버네티스 네이티브 OS 개발 계획서 (가칭 NokOS).pdf` (26쪽)를 Markdown으로 옮긴 것입니다.
> 원본의 그림 3개(노드 구조, 단계별 일정, 관리 웹 콘솔 구조)는 텍스트로 옮기지 못해 자리만 표시했습니다.

## 목차

1. [개요](#1-개요)
2. [목표와 범위](#2-목표와-범위)
3. [성공 지표와 측정 원칙](#3-성공-지표와-측정-원칙)
4. [아키텍처 개요](#4-아키텍처-개요)
5. [구성 요소 상세 설계](#5-구성-요소-상세-설계)
6. [보안 설계](#6-보안-설계)
7. [기술 스택과 저장소 구조](#7-기술-스택과-저장소-구조)
8. [개발 환경과 빌드·릴리스 파이프라인](#8-개발-환경과-빌드릴리스-파이프라인)
9. [단계별 로드맵](#9-단계별-로드맵)
10. [착수 단계 상세 작업 (WBS)](#10-착수-단계-상세-작업-wbs)
11. [일정과 인력 계획](#11-일정과-인력-계획)
12. [테스트·검증 전략](#12-테스트검증-전략)
13. [리스크와 대응](#13-리스크와-대응)
14. [주요 설계 결정 (ADR)](#14-주요-설계-결정-adr)
15. [미결정 사항과 다음 단계](#15-미결정-사항과-다음-단계)
- [부록 A. 관리 웹 콘솔](#부록-a-관리-웹-콘솔)

---

## 1. 개요

NokOS(가칭)는 Rust로 작성한 쿠버네티스 워커 노드 전용 OS입니다. 컨테이너 런타임과 노드 에이전트를 별도 서비스로 올리지 않고 OS 자체 기능으로 내장합니다. 목표는 같은 하드웨어에서 기존 컨테이너 OS보다 빠른 노드 기동, 낮은 노드 오버헤드, 높은 Pod 밀도를 수치로 증명하는 것입니다.

**한 줄 정의: 최소 리눅스 커널 위에 Rust 바이너리 하나, 그 바이너리가 곧 쿠버네티스 노드인 OS.**

### 배경

- 일반적인 쿠버네티스 노드는 범용 리눅스 위에 systemd, containerd, Pod별 shim, runc, kubelet이 각각 별도 프로세스로 쌓여 있습니다.
- 이 계층들은 gRPC와 프로세스 경계를 여러 번 넘으며 통신하고, 그 비용이 노드 메모리와 Pod 기동 지연의 고정 비용이 됩니다.
- Talos, Flatcar, Bottlerocket 같은 컨테이너 OS는 범용 배포판을 덜어냈지만, 런타임과 kubelet은 여전히 별도 서비스로 올립니다.
- 실행 중인 컨테이너는 결국 리눅스 프로세스입니다. 따라서 개선 여지는 앱 실행 자체보다 노드 기동, 노드 오버헤드, Pod 생명주기에 있습니다.

### 기존 컨테이너 OS와의 차이

| 구분 | 기존 컨테이너 OS | NokOS |
|---|---|---|
| init | systemd 또는 자체 init | Rust PID 1 (최소 감독자) |
| 컨테이너 런타임 | containerd·CRI-O 데몬 + Pod별 shim + runc | OS 코어(nokd)에 내장, shim·pause 컨테이너 없음 |
| 노드 에이전트 | Go kubelet 별도 서비스 | 1단계는 kubelet 유지, 이후 Rust 에이전트로 흡수 |
| 커널 | 범용 설정 + 다수의 모듈 | 대상 하드웨어 기능만 내장, 모듈 로딩 금지 |
| 컨테이너 이미지 | tar 레이어 압축 해제 | erofs 직접 마운트, 지연 로딩 (2단계) |
| 최적화 기준 | 범용성 | 워크로드 프로필과 벤치마크 수치 |

이름은 Rust의 우리말 '녹'과 쿠버네티스를 OS에 '녹인다'는 뜻을 함께 담은 가칭입니다. 상표와 프로젝트명 충돌을 확인한 뒤 확정합니다.

## 2. 목표와 범위

v1.0까지의 범위는 "KVM 기반 VM에서 도는 x86_64 쿠버네티스 워커 노드"로 한정합니다. 컨트롤 플레인과 범용 서버 용도는 범위에서 제외합니다.

### 목표

1. Rust PID 1과 최소 커널로 부팅되는 불변(immutable) OS를 만든다.
2. 컨테이너 런타임, 이미지 관리, CRI 서버를 OS 코어(nokd)에 내장한다.
3. 업스트림 kubelet과 연동해 표준 쿠버네티스 클러스터에 워커로 합류한다 (호환 모드).
4. A/B 업데이트, 자동 롤백, dm-verity 무결성 검증, Secure Boot를 제공한다.
5. SSH와 쉘 없이 gRPC 관리 API로만 운영한다.
6. 기존 컨테이너 OS 대비 성능 우위를 재현 가능한 벤치마크로 증명한다.
7. kubelet 기능을 Rust 노드 에이전트로 단계적으로 흡수한다 (네이티브 모드).

### 비목표 (v1.0까지)

- **컨트롤 플레인 노드(etcd, kube-apiserver) 운영**: 매니지드 쿠버네티스나 기존 배포판을 사용한다.
- **범용 서버 용도**: 패키지 매니저, 대화형 쉘, GUI를 제공하지 않는다.
- **쿠버네티스 외 오케스트레이터와 Docker 데몬·CLI 호환**: OCI 이미지·런타임 표준 준수로 대신한다.
- **리눅스가 아닌 커널 개발**: 커널은 업스트림 LTS를 설정만 바꿔 사용한다.
- **폭넓은 하드웨어 지원**: 대상 프로필 밖의 드라이버는 넣지 않는다.

### 대상 환경

| 항목 | 1차 (v0.1~v0.5) | 2차 (v0.6~v1.0) |
|---|---|---|
| CPU 아키텍처 | x86_64 | arm64 추가 |
| 플랫폼 | QEMU/KVM (virtio 장치) | 퍼블릭 클라우드 1곳 + 베어메탈 1종 |
| 쿠버네티스 | 착수 시점 최신 마이너 버전 1개 | 최신 마이너 버전 3개 |
| 노드 역할 | 워커 | 워커 (컨트롤 플레인은 v1.0 이후 검토) |
| Pod 네트워크 (CNI) | 표준 플러그인(bridge), Cilium | Calico, Flannel 추가 검증 |

## 3. 성공 지표와 측정 원칙

성공 여부는 같은 VM 사양에서 Talos Linux 대비 수치로 판단합니다. 아래 목표치는 초기 가설이며, Phase 5에서 기준값을 실제로 측정한 뒤 확정합니다.

| # | 지표 | 정의 | 측정 방법 | 초기 목표 (가설) |
|---|---|---|---|---|
| 1 | 노드 합류 시간 | 전원 투입부터 노드 Ready까지 | 부팅 단계별 타임스탬프 + API 서버 노드 이벤트 | Talos 대비 30% 이상 단축 |
| 2 | 유휴 노드 메모리 | Pod 0개일 때 커널과 노드 구성 요소가 쓰는 메모리 | /proc/meminfo, 프로세스 RSS, cgroup memory.current | Talos 대비 30% 이상 절감 |
| 3 | Pod당 고정 오버헤드 | Pod 1개를 더할 때 늘어나는 노드 측 메모리 (앱 제외) | Pod 0·50·100·250개에서 측정 후 기울기 계산 | shim 제거로 기존 대비 50% 이상 절감 |
| 4 | Pod 콜드 스타트 | Pod 생성 요청부터 Running까지, 이미지 캐시 유무 분리 | CRI 호출별 트레이싱 span | p50과 p99 모두 단축 |
| 5 | Pod 처리량 | 초당 생성·삭제할 수 있는 Pod 수 | 부하 생성기로 반복 생성·삭제 | 기존 대비 향상 |
| 6 | 노드 에이전트 CPU | 안정 상태에서 nokd와 kubelet의 CPU 사용량 | cgroup cpu.stat | 기존 대비 절감 |
| 7 | 호환성 | CRI 검증과 쿠버네티스 적합성 테스트 통과율 | critest, Sonobuoy 또는 Hydrophone | critest 전 항목, 적합성 대상 항목 전부 |
| 8 | 안정성 | nokd 재시작이나 업데이트 실패 때 워크로드 생존 | 장애 주입 테스트 | 의도하지 않은 컨테이너 중단 0건 |

### 측정 원칙

- **비교 대상**: Ubuntu LTS + kubeadm + containerd(일반 기준), Talos Linux(주 경쟁 기준), 여력이 있으면 Flatcar와 Bottlerocket.
- **동일 조건**: 같은 호스트, 같은 VM 사양(vCPU, 메모리, 디스크), 같은 쿠버네티스 버전, 같은 CNI, 같은 로컬 레지스트리 미러.
- **반복과 통계**: 지표마다 최소 30회 측정하고 p50, p95, p99와 분산을 보고합니다. 첫 회(워밍업)는 따로 기록합니다.
- **재현성**: 벤치마크 스크립트, 환경 정의, 원시 데이터를 저장소에 함께 두어 누구나 같은 명령으로 다시 돌릴 수 있게 합니다.
- **계측 내장**: 부팅 단계, CRI 호출, 이미지 풀·언팩, 네트워크 설정마다 tracing span과 메트릭을 처음부터 넣습니다. 구현을 먼저 하고 개선은 나중에 하더라도, 개선할 곳을 찾을 데이터는 처음부터 쌓습니다.
- **회귀 감시**: 야간 CI에서 핵심 지표를 측정하고, 직전 대비 5% 이상 나빠지면 경보를 냅니다.

## 4. 아키텍처 개요

시스템은 최소 커널, Rust PID 1(nok-init), 노드 데몬(nokd) 세 층으로 이뤄집니다. 컨테이너 프로세스는 containerd, shim, runc 같은 중간 데몬 없이 nokd가 직접 만듭니다.

강조된 nokd 한 프로세스가 기존 노드에서 containerd, Pod별 shim, runc, pause 컨테이너가 나눠 하던 일을 맡습니다.

> 📊 **그림: NokOS 노드 구조 · 커널, nok-init, nokd 3개 층** (원본 PDF 4쪽 참고)

### 프로세스 모델

1. **nok-init (PID 1)**: 마운트, 서비스 감독, 좀비 회수, fd 보관, 종료만 맡습니다. 죽으면 커널 패닉이므로 가장 작고 단단하게 만듭니다.
2. **nokd**: 언제든 재시작될 수 있다고 가정하고 설계합니다. nok-init와 별도 바이너리로 만듭니다 (ADR-002).
3. **kubelet (호환 모드)**: nok-init가 감독하는 별도 프로세스입니다. 네이티브 모드에서는 nokd 안의 nok-agent가 대신합니다.
4. **컨테이너 프로세스**: nokd가 child subreaper로서 직접 부모가 됩니다.

### nokd가 재시작될 때 컨테이너를 지키는 방법

containerd는 Pod마다 shim 프로세스를 둬서, 데몬이 재시작돼도 컨테이너가 살아 있게 합니다. NokOS는 shim 없이 같은 효과를 냅니다.

- **상태 기록**: Pod와 컨테이너 상태를 `/run/nok/state`에 원자적으로 기록합니다.
- **부모 승계**: nokd가 죽으면 컨테이너는 PID 1로 재부모화되고, nok-init가 종료 코드를 보관합니다. 재시작된 nokd는 pidfd로 감시를 다시 걸고 보관된 종료 코드를 가져갑니다.
- **입출력 유지**: 컨테이너 표준 출력·오류 파이프를 nok-init의 fd 보관소에 맡겨, 재시작 중에도 파이프가 닫히지 않게 합니다.

### Pod 생성 흐름 (호환 모드)

1. 스케줄러가 Pod를 이 노드에 배정하면 kubelet이 감시로 알아챕니다.
2. **RunPodSandbox**: nokd가 namespace를 만들어 고정하고(pause 컨테이너 없음), Pod cgroup과 네트워크(CNI ADD)를 설정합니다.
3. **PullImage**: 매니페스트와 레이어를 받아 다이제스트를 검증하고 스냅샷을 준비합니다.
4. **CreateContainer, StartContainer**: OCI 스펙을 만들고, 새 프로세스를 namespace에 넣고 cgroup에 배치한 뒤 seccomp와 capability를 적용해 실행합니다.
5. **상태 보고**: 컨테이너 상태 변화를 kubelet에 알립니다. Phase 5부터는 GetContainerEvents 스트림으로 보냅니다.

단계마다 tracing span을 남겨 어느 구간이 느린지 바로 볼 수 있게 합니다. 네이티브 모드에서는 2~4단계가 gRPC가 아닌 nokd 내부 함수 호출이 됩니다.

## 5. 구성 요소 상세 설계

구성 요소는 커널, nok-init, nokd 안의 여섯 모듈, 노드 에이전트로 나뉩니다. 각 요소는 1단계에서 호환성을, 2단계에서 성능을 우선하는 순서로 구현합니다.

### 5.1 커널

- **기준 버전**: 착수 시점의 최신 LTS 커널을 kernel.org에서 고르고, 이후 LTS 패치를 계속 따라갑니다.
- **설정 방식**: tinyconfig에서 출발해 필요한 기능만 더하는 조각(fragment) 파일로 관리합니다. 공통 조각에 하드웨어 프로필 조각(virt, 클라우드별, 베어메탈별)을 합칩니다.
- **모듈**: 기본값은 `CONFIG_MODULES=n`입니다. 하드웨어 프로필상 꼭 필요할 때만 서명된 모듈을 허용합니다(`MODULE_SIG_FORCE`). 지금은 모듈 없이 모든 기능을 `=y`로 넣고, `cargo xtask kernel`이 이를 검사합니다(ADR-015).
- **initramfs**: `dm-mod.create=` 커널 파라미터로 initramfs 없이 dm-verity 장치를 구성하는 방안을 먼저 검토합니다. 부팅 단계가 하나 줄어듭니다. Phase 1은 initramfs 없이 커널이 erofs 루트를 바로 마운트합니다(ADR-015).
- **제외 대상**: 사운드, 무선랜·블루투스, 그래픽(DRM), 베어메탈이 아닌 프로필의 USB, 구형 파일시스템, 쓰지 않는 디버그 기능.

| 영역 | 커널 옵션 (예) | 용도 |
|---|---|---|
| 격리 | NAMESPACES, UTS_NS, IPC_NS, PID_NS, NET_NS, USER_NS | 컨테이너 namespace |
| 자원 제어 | CGROUPS, MEMCG, CGROUP_SCHED, CFS_BANDWIDTH, CPUSETS, CGROUP_PIDS, BLK_CGROUP, CGROUP_HUGETLB, CGROUP_BPF, PSI | cgroup v2, 장치 제어, 압력 지표 |
| 파일시스템 | OVERLAY_FS, EROFS_FS, EROFS_FS_ONDEMAND, EXT4_FS, TMPFS, VFAT_FS | 이미지, rootfs, 상태 파티션, ESP |
| 무결성·암호화 | BLK_DEV_DM, DM_VERITY, DM_CRYPT | 읽기 전용 rootfs 검증, 상태 파티션 암호화 |
| 네트워크 | VETH, BRIDGE, VXLAN, GENEVE, NETKIT, NF_TABLES, NF_CONNTRACK, NET_CLS_BPF, NET_SCH_INGRESS | Pod 네트워크, CNI와 kube-proxy 호환 |
| eBPF | BPF_SYSCALL, BPF_JIT, BPF_JIT_ALWAYS_ON, DEBUG_INFO_BTF, BPF_LSM | 관측, 네트워크, 보안 정책 |
| 스케줄러 | SCHED_CLASS_EXT | sched_ext 확장 스케줄러 (Phase 7) |
| 보안 | SECCOMP_FILTER, SECURITY_LANDLOCK, SECURITY_LOCKDOWN_LSM | 시스템 콜 필터, 커널 잠금 |
| 가상 장치 | VIRTIO_PCI, VIRTIO_BLK, VIRTIO_NET, VIRTIO_CONSOLE, HW_RANDOM_VIRTIO | 1차 대상인 QEMU/KVM |

**스토리지 주의**: NFS·iSCSI 볼륨은 CSI 드라이버가 커널 기능을 요구합니다. 지원할 스토리지에 맞춰 내장 여부를 정합니다.

### 5.2 nok-init (PID 1)

PID 1이 죽으면 커널 패닉이 일어납니다. 그래서 nok-init는 꼭 필요한 일만 하고 나머지는 nokd에 맡깁니다.

1. **초기 마운트**: `/proc`, `/sys`, `/dev`(devtmpfs), `/dev/pts`, `/dev/shm`, `/run`, `/tmp`, `/sys/fs/cgroup`(cgroup2), `/sys/fs/bpf`
2. **로그**: `/dev/kmsg`와 시리얼 콘솔에 기록
3. **상태 파티션 준비**: 최초 부팅 때 포맷하고 디스크 크기에 맞게 늘린 뒤 `/var`에 마운트. 실제 작업은 nok-init이 한 번 실행하는 도우미 `nok-state`가 하고, 실패하면 `/var`는 tmpfs가 됩니다(ADR-014)
4. **기본 설정**: 호스트 이름, sysctl 프로필, 머신 설정 위치 확인
5. **서비스 감독**: nokd와 kubelet(호환 모드)을 순서대로 띄우고, 비정상 종료 시 지수 백오프로 재시작
6. **좀비 회수와 종료 코드 보관**: 재부모화된 컨테이너 프로세스의 종료 코드를 nokd가 가져갈 때까지 보관
7. **fd 보관소**: unix socket과 SCM_RIGHTS로 nokd의 파일 디스크립터(컨테이너 입출력 파이프 등)를 맡았다가 돌려줌
8. **종료**: 신호나 관리 API 요청을 받으면 서비스를 역순으로 멈추고 sync, 언마운트 후 재부팅 또는 전원 차단

**구현 원칙:**

- 비동기 런타임 없이 단일 스레드 이벤트 루프(epoll, signalfd, pidfd)로 작성합니다.
- 패닉 금지 정책을 둡니다. unwrap·expect를 린트로 막고, 모든 오류를 기록한 뒤 계속 동작합니다.
- 외부 크레이트를 최소화합니다(rustix 중심). 상태 머신은 속성 기반 테스트와 퍼징 대상입니다.

### 5.3 nokd (노드 데몬)

nokd는 CRI 서버, 런타임, 이미지, 네트워크, 관리 API, 업데이트 모듈을 한 프로세스 안에서 실행합니다. 모듈끼리는 함수 호출로 연결하고, 바깥과 만나는 지점만 gRPC를 씁니다.

- **바이너리 구성**: nok-init와 같은 바이너리를 실행 이름으로 나누는 방식(멀티콜)과 별도 바이너리 방식 중 ADR-002에서 정합니다.
- **비동기 런타임**: tokio를 씁니다.
- **메모리 할당기**: musl 기본 malloc은 멀티스레드 성능이 낮아 mimalloc 또는 jemalloc을 씁니다.
- **상태 저장**: 휘발 상태는 `/run/nok`, 영속 상태는 `/var/lib/nok`에 원자적 쓰기(임시 파일 작성 후 rename)로 저장합니다.
- **재시작 내성**: nokd가 죽었다 살아나도 실행 중인 컨테이너는 유지돼야 합니다. 방법은 4장의 프로세스 모델에 정리합니다.

### 5.4 컨테이너 런타임

- **표준**: OCI 런타임 스펙을 따릅니다. youki의 libcontainer 크레이트를 쓰는 안과 직접 구현하는 안을 Phase 2 초에 비교해, 필요한 부분만 직접 구현하기로 정했습니다(ADR-004).
- **cgroup**: v2 전용, cgroupfs 드라이버(systemd 없음)입니다. 컨테이너 cgroup은 kubelet이 넘겨주는 cgroup_parent 아래에 만듭니다(Phase 2에서는 `/nok/<id>`). 제한은 메모리·CPU·cpuset·pids이고, OOM이면 컨테이너 전체를 종료합니다(`memory.oom.group`). cpu.shares는 runc 1.3.2·crun 1.23과 같은 2차식으로 cpu.weight로 바꿉니다(#68).
- **보안 기본값**: RuntimeDefault seccomp 프로파일, 최소 capability, no_new_privs, /proc·/sys 마스킹 경로를 적용합니다. 프로필·capability·경로 목록은 containerd 기본값을 옮겨 오고 버전을 고정합니다(#74). seccomp를 걸면 no_new_privs가 항상 켜집니다(seccompiler의 동작, 알려진 차이). user namespace(`hostUsers: false`)는 Phase 6 이후 지원합니다.
- **pause 컨테이너 제거**: 네트워크·IPC·UTS namespace는 nsfs 파일을 bind mount해 고정(pinning)합니다. PID namespace를 공유하는 Pod(shareProcessNamespace)에만 초소형 pod-init 프로세스를 둡니다.
- **로그**: CRI 로그 형식(시각, 스트림, 태그, 내용)으로 `/var/log/pods` 아래에 쓰고 크기 기준으로 회전합니다. ReopenContainerLog를 지원합니다.
- **자원 변경**: UpdateContainerResources 요청을 cgroup 파일에 바로 반영해 실행 중 Pod 자원 변경에 대응합니다.
- **통계**: cgroup v2의 cpu.stat, memory.current, memory.stat, io.stat, pids.current와 PSI 파일에서 컨테이너·Pod 통계를 만듭니다.

### 5.5 이미지 관리

- **다운로드**: OCI Distribution 규격을 따릅니다. 인증(토큰, 기본 인증, kubelet이 넘기는 자격 증명), 레지스트리 미러, 레이어 동시 다운로드, 다이제스트 검증, 재시도를 지원합니다.
- **저장**: 콘텐츠 주소 기반 저장소(`/var/lib/nok/images`)에 두고, 이미지 이름은 이름마다 파일 하나로 기록합니다(#66). 처음 계획은 `/var/lib/nok/content`와 임베디드 KV 저장소(예: redb)였습니다.
- **스냅샷 1단계 (호환)**: tar 레이어를 풀어 overlayfs 하위 계층으로 씁니다.
- **스냅샷 2단계 (성능)**: 레이어를 erofs 이미지로 바꿔 바로 마운트합니다. 이어서 필요한 블록만 늦게 가져오는 지연 로딩(erofs on-demand 등)을 검토합니다.
- **안전**: tar 경로 탈출(`../`, 절대 경로, 심볼릭 링크), 화이트아웃 처리, 압축 폭탄을 방어하고 퍼징 대상으로 둡니다.
- **정리**: 쓰지 않는 이미지와 레이어를 지우고, kubelet 이미지 GC를 위해 ImageFsInfo를 정확히 보고합니다.
- **사전 적재**: 설정에 지정한 이미지를 OS 이미지 빌드 때 상태 파티션에 미리 넣어 콜드 스타트를 줄입니다.

### 5.6 CRI 서버

kubelet과는 unix socket(`/run/nok/cri.sock`) 위의 CRI v1 gRPC로 연결합니다(tonic 사용). proto는 kubelet과 같은 마이너의 `kubernetes/cri-api` 태그(Phase 3 착수 때 v0.37.4)에서 복사해 두고, 생성 코드를 커밋합니다(#94 결정 1).

| 우선순위 | RPC | 시점 |
|---|---|---|
| P0 | Version, Status, RuntimeConfig, RunPodSandbox, StopPodSandbox, RemovePodSandbox, PodSandboxStatus, ListPodSandbox, CreateContainer, StartContainer, StopContainer, RemoveContainer, ListContainers, ContainerStatus, PullImage, ImageStatus, ListImages, RemoveImage, ImageFsInfo | Phase 3 전반 |
| P1 | ExecSync, Exec, Attach, PortForward, ContainerStats, ListContainerStats, PodSandboxStats, ListPodSandboxStats, UpdateContainerResources, ReopenContainerLog, UpdateRuntimeConfig | Phase 3 후반 |
| P2 | GetContainerEvents(이벤트 기반 상태 보고), ListMetricDescriptors, ListPodSandboxMetrics | Phase 5 |
| P3 | CheckpointContainer, CheckpointPod, RestorePod, UpdatePodSandboxResources, Stream* 목록 RPC | 필요할 때 |

- **RuntimeConfig**: kubelet은 이 RPC로 cgroup 드라이버를 런타임에게 묻습니다(KEP-4033, 1.34 GA). kubelet의 `cgroupDriver` 설정은 폐기 예정이라 P0로 둡니다. 구현하지 않는 RPC는 `Unimplemented`로 답합니다.
- **스트리밍 서버**: exec, attach, port-forward는 kubelet이 프록시하는 별도 HTTP 스트리밍 서버가 필요합니다. WebSocket 전환(KEP-4006, 1.38 GA)은 API 서버와 kubelet 사이의 일이고, kubelet과 런타임 사이는 SPDY입니다. 그래서 SPDY만 직접 구현하고, 127.0.0.1의 임의 포트와 1회용 토큰을 씁니다(#94 결정 2). Phase 3 첫 작업으로 기술 검증(spike)을 합니다.
- **검증**: cri-tools의 critest와 crictl로 확인합니다.

### 5.7 네트워크

- **노드 네트워크 (Phase 1)**: DHCPv4, 정적 IP, DNS(resolv.conf 생성), SNTP 시간 동기화를 직접 구현합니다. 시간이 틀리면 TLS 인증서 검증이 실패하므로 시간 동기화는 Phase 1 필수입니다. IPv6는 2차입니다.
- **Pod 네트워크 1단계 (호환)**: CNI 스펙 1.x 실행기를 구현해 표준 플러그인(bridge, host-local, portmap)과 Cilium·Calico를 그대로 씁니다. 루프백은 플러그인 대신 nokd가 샌드박스를 만들 때 직접 올립니다. 세 플러그인은 버전을 고정해 rootfs(`/usr/libexec/cni`)에 넣고, DaemonSet이 설치하는 CNI를 위해 `/opt/cni/bin`과 `/etc/cni/net.d`는 쓰기 가능하게 둡니다(#94 결정 4). hostNetwork Pod와 hostPort를 지원합니다.
- **Pod 네트워크 2단계 (성능)**: netlink를 직접 호출해 veth 또는 netkit 장치, 주소, 경로를 CNI 프로세스 실행 없이 설정합니다. eBPF(aya) 데이터패스와 kube-proxy 대체는 Cilium 연동과 비교해 정합니다.

### 5.8 노드 에이전트

- **호환 모드 (Phase 3~5)**: 업스트림 kubelet 정적 바이너리를 rootfs에 넣고 nok-init가 감독합니다. 공식 바이너리는 glibc에 동적 링크되어 있어, 같은 버전의 소스에서 `CGO_ENABLED=0`으로 직접 빌드합니다(#94 결정 5). nokd가 KubeletConfiguration을 만들고(`containerRuntimeEndpoint: unix:///run/nok/cri.sock`, cgroup 드라이버는 CRI `RuntimeConfig`로 알림), 클러스터 합류는 부트스트랩 토큰 기반 TLS 부트스트랩을 씁니다.
- **네이티브 모드 (Phase 6~)**: kube-rs 기반 nok-agent가 nokd 안에서 동작하며, CRI gRPC 없이 런타임을 함수로 직접 부릅니다.
- **전환 전략**: 모드는 노드 단위로 고릅니다. 네이티브 모드 노드에는 taint(예: `nokos/native-agent`)를 걸고, 검증된 워크로드만 toleration으로 올립니다. 적합성 테스트 통과 범위가 넓어지면 taint를 뗍니다.

| 기능 | 우선순위 |
|---|---|
| 노드 등록, Lease 하트비트, 노드 상태·조건 보고 | P0 |
| 자기 노드에 배정된 Pod 감시, Pod 생명주기, 상태 보고 | P0 |
| 프로브(exec, HTTP, TCP, gRPC)와 재시작 정책 | P0 |
| 볼륨: emptyDir, configMap, secret, projected(서비스 어카운트 토큰), downwardAPI, hostPath | P0 |
| 자원 관리: QoS 클래스, cgroup 설정, 할당 가능량(allocatable) | P0 |
| kubelet API: 로그, exec·attach·port-forward, /stats/summary, /metrics/resource | P1 |
| 축출(eviction): 메모리·디스크·PSI 압력 기반 | P1 |
| 정적 Pod, 이미지·컨테이너 GC | P1 |
| CSI 볼륨, 디바이스 플러그인, DRA | P2 |

### 5.9 관리 API와 머신 설정

- **접근**: gRPC + mTLS(rustls)이며, 노드 설정 때 발급한 클라이언트 인증서로만 들어옵니다. 권한은 읽기, 운영, 관리 세 단계로 나눕니다.
- **API**: 버전·상태 조회, 설정 조회·검증·적용(재부팅 필요 여부 표시), 로그 스트림(커널, nok-init, nokd, kubelet), 서비스 상태, 재부팅·종료, 업데이트(대상 지정, 진행 상황, 롤백), 진단 번들 수집, 감사 기록이 남는 디버그 컨테이너 실행.
- **CLI**: nokctl은 이 API의 얇은 클라이언트이며, 여러 노드에 같은 명령을 한 번에 보낼 수 있습니다.
- **머신 설정 (YAML)**: 클러스터 엔드포인트·CA·부트스트랩 토큰, 노드 라벨·taint, 네트워크, sysctl·커널 튜닝 프로필, 워크로드 프로필, 레지스트리 미러, 사전 적재 이미지를 담습니다. 스키마는 Rust 타입에서 JSON Schema로 생성해 문서와 검증에 씁니다.
- **설정 전달**: 커널 커맨드라인의 URL, 클라우드 메타데이터 서비스, 설정 드라이브(라벨이 붙은 디스크), 관리 API 중 하나로 받습니다.

### 5.10 업데이트

파티션 유형은 Discoverable Partitions Specification의 GUID를 따릅니다. 커널과 커맨드라인(verity 루트 해시 포함)은 서명된 UKI 하나로 묶습니다.

| 파티션 | 내용 | 형식 |
|---|---|---|
| ESP | UKI-A, UKI-B, 부트로더 | FAT32 |
| ROOT-A, ROOT-B | 읽기 전용 rootfs | erofs |
| VERITY-A, VERITY-B | rootfs 해시 트리 | dm-verity |
| STATE | 이미지, Pod 볼륨, 로그, 노드 ID, 설정 | ext4 (선택: LUKS2 + TPM) |

STATE 파티션 항목은 디스크 이미지가 미리 만들고, 노드는 첫 부팅 때 포맷하고 늘리기만 합니다(ADR-014). 파티션 크기와 순서, Phase 1에서 비워 두는 B 슬롯과 VERITY 칸은 ADR-015를 따릅니다.

1. 관리 API로 새 버전을 지정합니다. OS 이미지는 서명된 OCI 아티팩트로 레지스트리에 올립니다.
2. 서명을 검증하고 비활성 슬롯에 rootfs, verity, UKI를 씁니다.
3. 다음 부팅 대상을 새 슬롯으로 바꾸고 시도 횟수(예: 3회)를 설정합니다.
4. 재부팅 후 헬스 체크(nokd 기동, API 서버 연결, 노드 Ready)를 통과하면 슬롯을 확정합니다.
5. 실패하거나 시간이 초과되면 이전 슬롯으로 자동 롤백합니다.

부팅 횟수 평가는 systemd-boot의 자동 부팅 평가(boot counting)를 쓰거나 자체 EFI 변수 로직으로 구현합니다. 노드 cordon·drain과 동시 업그레이드 수 조절은 Phase 6 이후 kube-rs 기반 업그레이드 컨트롤러가 맡고, 그 전에는 nokctl 스크립트로 조율합니다.

### 5.11 관측

- **로그**: tracing 기반 구조화 로그를 콘솔, 메모리 링 버퍼, 원격(OTLP, syslog)으로 보냅니다.
- **메트릭**: nokd가 Prometheus 형식 엔드포인트를 엽니다. 부팅 단계 시간, CRI 호출 지연 히스토그램, 이미지 풀·언팩 시간, 오류 수, 자체 CPU·메모리를 내보냅니다.
- **트레이스**: Pod 생성 전 과정을 OpenTelemetry span으로 남깁니다. 성능 개선 작업의 기본 데이터가 됩니다.
- **부팅 타임라인**: 커널 시작부터 노드 Ready까지 단계별 시각을 기록하고 관리 API로 조회합니다.

## 6. 보안 설계

보안의 기본은 "바꿀 수 없는 OS, 검증되는 부팅, 쉘 없는 관리"입니다. 방어 대상은 컨테이너 탈출을 노리는 워크로드, 네트워크상의 공격자, 빌드·배포 과정의 공급망 변조이며, 물리 접근 공격은 선택적으로 다룹니다.

| 영역 | 설계 | 적용 시점 |
|---|---|---|
| 부팅 신뢰 사슬 | UEFI Secure Boot → 서명된 UKI → 커맨드라인의 dm-verity 루트 해시 → 검증된 읽기 전용 rootfs | Phase 4 |
| 측정 부팅 | TPM 2.0 PCR 측정, 원격 증명(attestation)을 통과한 노드만 클러스터 합류 (선택) | Phase 7 이후 |
| 커널 | 모듈 로딩 금지, lockdown(integrity 모드), 불필요한 기능 제거로 공격 면 축소 | Phase 1~4 |
| 상태 데이터 | STATE 파티션 LUKS2 암호화, 키는 TPM에 바인딩 (선택) | Phase 4 이후 |
| 관리 접근 | 쉘·SSH 없음, gRPC mTLS, 읽기·운영·관리 권한 구분, 모든 변경에 감사 로그 | Phase 1~4 |
| 컨테이너 격리 | seccomp RuntimeDefault, 최소 capability, no_new_privs, 마스킹 경로, user namespace | Phase 2~6 |
| nokd 자체 | 특권 작업 분리 검토, 모든 외부 입력 검증, 파서 퍼징 | 상시 |
| 공급망 | 재현 가능한 빌드, cargo-deny·cargo-audit·cargo-vet, SBOM(CycloneDX 또는 SPDX), Sigstore(cosign) 서명, 빌드 출처 증명(SLSA provenance) | Phase 0부터 |
| 취약점 대응 | 커널 LTS와 의존성 CVE 감시, 치명적 취약점은 정해진 기한(예: 7일) 안에 보안 릴리스 | Phase 4 이후 |
| 디버깅 | 운영 이미지에는 쉘 없음. 별도 디버그 이미지 또는 감사 기록이 남는 디버그 컨테이너만 허용 | Phase 1부터 |

- **서명 키**: 개발용 키와 릴리스용 키를 분리하고, 릴리스 키는 HSM이나 클라우드 KMS에 둡니다.
- **eBPF 프로그램**: GPL 전용 헬퍼를 쓰려면 GPL 호환 라이선스가 필요하므로 이중 라이선스로 둡니다.
- **외부 점검**: v1.0 전에 외부 보안 점검을 한 번 받습니다.

## 7. 기술 스택과 저장소 구조

OS 유저스페이스 전체를 Rust stable, musl 정적 링크, Cargo 워크스페이스 하나로 관리합니다. 크레이트 이름은 작성 시점 기준이며 Phase 0에서 유지보수 상태를 다시 확인합니다.

| 영역 | 선택 | 비고 |
|---|---|---|
| 언어·툴체인 | Rust stable (rust-toolchain.toml로 버전 고정), edition 2024 | 최소 지원 버전 정책 명시 |
| 빌드 타깃 | x86_64-unknown-linux-musl, 2차 aarch64-unknown-linux-musl | 정적 바이너리 |
| 메모리 할당기 | mimalloc 또는 jemalloc | musl malloc 성능 보완 |
| 시스템 호출 | rustix, nix | nok-init는 rustix 중심 |
| 비동기 | tokio | nokd 전용, nok-init는 사용 안 함 |
| gRPC·Protobuf | tonic, prost, tonic-build | CRI, 관리 API |
| TLS | rustls | mTLS |
| OCI | oci-spec, oci-client | 스펙 타입, 레지스트리 클라이언트 |
| 런타임 | 직접 구현 (rustix, seccompiler) | ADR-004 |
| 쿠버네티스 | kube-rs, k8s-openapi | 네이티브 에이전트, 업그레이드 컨트롤러 |
| 네트워크 | rtnetlink, netlink-packet-route | netlink 직접 호출 |
| eBPF | aya (대안 libbpf-rs), sched_ext용 scx 계열 크레이트 | 관측, 네트워크, 스케줄러 |
| 메타데이터 저장 | redb (임베디드 KV) | 이미지·상태 메타데이터 |
| 설정 | serde, 유지보수 중인 serde 호환 YAML 크레이트, schemars | 머신 설정과 JSON Schema |
| 관측 | tracing, tracing-subscriber, opentelemetry, prometheus-client | 로그, 트레이스, 메트릭 |
| 테스트 | cargo-nextest, proptest, cargo-fuzz, miri | 단위, 속성, 퍼징, unsafe 검증 |
| 공급망 | cargo-deny, cargo-audit, cargo-vet, cargo-cyclonedx | 라이선스·취약점 검사, SBOM |
| 외부 바이너리 | kubelet, CNI 플러그인 (Go 정적 바이너리) | 호환 모드에서만, Phase 6 이후 단계적 제거 |

### 저장소 구조

```text
nokos/
├─ Cargo.toml              # 워크스페이스
├─ rust-toolchain.toml
├─ crates/
│  ├─ nok-init/            # PID 1
│  ├─ nokd/                # 노드 데몬 진입점
│  ├─ nok-runtime/         # 컨테이너 생성·감독, cgroup
│  ├─ nok-image/           # 레지스트리, 저장소, 스냅샷
│  ├─ nok-cri/             # CRI gRPC, 스트리밍 서버
│  ├─ nok-net/             # 노드·Pod 네트워크, CNI 실행기
│  ├─ nok-agent/           # 네이티브 노드 에이전트 (Phase 6)
│  ├─ nok-api/             # 관리 API proto와 서버
│  ├─ nok-config/          # 머신 설정 스키마·검증
│  ├─ nok-update/          # A/B 업데이트, 부팅 평가
│  ├─ nok-telemetry/       # 로그·메트릭·트레이스
│  ├─ nok-common/          # 공통 오류, 원자적 파일 쓰기 등
│  ├─ nok-state/           # STATE 파티션 포맷·확장·마운트 (ADR-014)
│  └─ nokctl/              # 운영자 CLI
├─ ebpf/                   # eBPF 프로그램 (GPL 호환 라이선스)
├─ kernel/
│  ├─ base.config          # 공통 조각
│  └─ profiles/            # virt, 클라우드별, 베어메탈별
├─ image/                  # rootfs 구성, 파티션 정의
├─ xtask/                  # 빌드·이미지·VM 실행 자동화
├─ bench/                  # 벤치마크 하네스와 결과
├─ tests/                  # VM 통합 테스트, 장애 주입
└─ docs/
   └─ adr/                 # 설계 결정 기록
```

### 코드 규칙

- unsafe 블록에는 SAFETY 주석을 필수로 답니다. unsafe가 들어간 PR은 머지 전에 사람 리뷰어 1명(저장소 관리자)의 승인과, 코드를 쓴 에이전트와 다른 AI의 리뷰 1회를 받습니다. AI 리뷰는 unsafe 위치마다 판단을 PR 댓글로 남깁니다. 함께할 사람 리뷰어가 생기면 사람 2명 승인으로 되돌립니다(AGENTS.md).
- 라이브러리 크레이트는 thiserror로 오류 타입을 정의하고, anyhow는 바이너리 경계에서만 씁니다.
- clippy 경고를 CI에서 오류로 처리하고, nok-init는 unwrap·expect·panic 계열 린트를 금지합니다.
- 커밋 메시지는 Conventional Commits를 따르고, 변경 이력은 이것으로 자동 생성합니다.

## 8. 개발 환경과 빌드·릴리스 파이프라인

모든 빌드는 버전이 고정된 빌더 컨테이너 안에서 `cargo xtask` 명령으로 실행해, 누가 빌드해도 같은 결과가 나오게 합니다.

### 개발 환경

- **호스트**: KVM을 쓸 수 있는 x86_64 리눅스 (노드 VM 여러 대를 띄울 수 있는 메모리 권장)
- **가상화**: QEMU, OVMF(UEFI 펌웨어), swtpm(가상 TPM)
- **레지스트리**: 로컬 OCI 레지스트리(예: zot)로 테스트 이미지와 OS 업데이트 아티팩트를 제공
- **테스트 클러스터**: 일반 VM에 컨트롤 플레인 1대(kubeadm 또는 k3s), NokOS 워커 VM N대

| 명령 | 하는 일 |
|---|---|
| `cargo xtask kernel` | 고정 버전 커널 소스에 설정 조각을 합쳐 빌드 |
| `cargo xtask build` | Rust 바이너리를 musl 정적 빌드 |
| `cargo xtask rootfs` | rootfs 구성 → erofs 이미지 → verity 해시 생성 |
| `cargo xtask uki` | UKI 생성, 개발 키로 서명 |
| `cargo xtask disk` | GPT 디스크 이미지(raw, qcow2) 조립 |
| `cargo xtask vm` | QEMU로 부팅하고 시리얼 콘솔 연결 |
| `cargo xtask cluster up` | 컨트롤 플레인 + 워커 N대 테스트 클러스터 생성 |
| `cargo xtask test vm` | VM 통합 테스트 실행 |
| `cargo xtask bench` | 벤치마크 실행과 결과 저장 |

### 빌드 파이프라인

1. **입력 고정**: 커널 소스 해시, Go 바이너리(kubelet, CNI) 해시, Cargo.lock을 저장소에 기록합니다.
2. **빌드**: 빌더 컨테이너에서 커널과 Rust 바이너리를 빌드합니다. SOURCE_DATE_EPOCH를 고정해 재현 가능한 빌드를 만듭니다.
3. **조립**: rootfs → mkfs.erofs → veritysetup format → 루트 해시를 커맨드라인에 넣어 UKI 생성 → GPT 디스크 이미지. Phase 1은 verity와 UKI 없이 커널 EFI stub과 내장 커맨드라인으로 부팅하고, 커널과 e2fsprogs 소스를 디스크 이미지 옆 `sources/`에 둡니다(ADR-015).
4. **서명**: UKI는 Secure Boot 키(sbsign), 릴리스 아티팩트는 cosign으로 서명합니다.
5. **산출물**: 디스크 이미지(raw, qcow2), 설치 ISO, 클라우드 이미지(2차), OCI 업데이트 아티팩트, SBOM, 체크섬.

### CI

VM 테스트에는 KVM을 쓸 수 있는 러너가 필요합니다. 자체 호스팅 러너를 기본으로 합니다.

| 단계 | 실행 시점 | 내용 |
|---|---|---|
| PR 검사 | 매 PR | fmt, clippy, 단위 테스트, cargo-deny, 전체 빌드 |
| 통합 | 매 PR (변경 영역별) | VM 부팅 테스트, critest 일부 |
| 야간 | 매일 | 전체 이미지 빌드, critest 전체, 적합성 테스트 일부, 벤치마크, 퍼징 |
| 릴리스 | 태그 | 전체 테스트, 적합성 테스트 전체, 서명·SBOM·배포 |

벤치마크는 다른 작업과 섞이지 않는 전용 베어메탈에서 돌려 측정 잡음을 줄입니다.

### 릴리스 정책

- **버전**: SemVer를 따르고, alpha → beta → stable 채널로 내보냅니다.
- **쿠버네티스 지원**: 각 릴리스가 최신 마이너 버전 3개를 지원하는 것을 목표로 합니다.
- **커널**: LTS를 따라가고, 보안 패치가 나오면 바로 패치 릴리스를 냅니다.
- **주기**: v1.0 이후 월 1회 정기 릴리스, 보안 릴리스는 수시로 냅니다.

## 9. 단계별 로드맵

착수 후 7개월 차에 표준 클러스터에 합류하는 워커 노드(MVP)를, 18개월 차에 v1.0을 목표로 합니다. 각 단계는 완료 기준을 통과해야 다음으로 넘어가고, 10개월 차 G3 게이트에서 성능 결과를 보고 방향을 다시 정합니다.

Phase 4와 Phase 5는 일부 겹쳐 진행하고, Phase 6 후반부터 Phase 7과 Phase 8을 함께 진행합니다.

> 📊 **그림: 단계별 일정 · 착수 후 개월, 게이트 4개** (원본 PDF 16쪽 참고)

### Phase 0 · 준비

- **작업**: 저장소와 워크스페이스, 빌더 컨테이너, xtask 뼈대, CI, ADR 확정, 계측 크레이트 뼈대, 테스트 클러스터 스크립트
- **산출물**: 빈 크레이트가 빌드되는 워크스페이스, 통과하는 CI, ADR 13건
- **완료 기준**: 새 개발자가 문서만 보고 1시간 안에 빌드와 테스트를 실행할 수 있음

### Phase 1 · 부팅 가능한 최소 OS (v0.1)

- **작업**: 최소 커널(virt), nok-init, 머신 설정 로드, 노드 네트워크(DHCP, DNS, SNTP), STATE 파티션, erofs rootfs, 관리 API 최소판, nokctl, 부팅 단계 계측
- **산출물**: QEMU(UEFI)에서 부팅되는 디스크 이미지
- **완료 기준 (G1)**: nokctl로 상태·로그 조회와 재부팅 가능, 부팅 100회 반복 무실패, 부팅 단계별 시간 기록

### Phase 2 · 컨테이너 런타임 내장 (v0.2)

- **작업**: ADR-004 결정, 컨테이너 생성·시작·정지·삭제, cgroup v2, seccomp·capability, 이미지 풀·저장·overlayfs 스냅샷, CRI 로그 형식, 감독 모델(subreaper, 종료 코드 보관, fd 보관소), 상태 영속화, 디버그용 `nokctl run`
- **산출물**: 컨테이너를 실행하는 이미지
- **완료 기준**: nginx·redis·postgres 같은 대표 이미지 실행, nokd를 강제 종료·재시작해도 컨테이너와 로그 유지, 메모리·CPU 제한 동작, 이미지 파서 퍼징 24시간 무충돌
- **OCI 런타임**: youki libcontainer 대신 필요한 부분만 직접 구현합니다. nokd가 스레드 하나짜리 도우미를 새로 실행하고, 도우미가 namespace를 나눈 뒤 fork합니다([ADR-004](adr/004-OCI-런타임-구현.md), 비교: [OCI 런타임 후보 비교](oci-runtime-comparison.md)).
- **감독 모델**: nok-init이 nokd마다 새 소켓 한 쌍으로 컨테이너 파이프 fd와 고아 프로세스의 종료 코드를 맡아 둡니다([ADR-016](adr/016-nok-init-보관소-프로토콜.md)).

### Phase 3 · CRI 서버와 kubelet 연동 (v0.3, MVP)

- **작업**: 스트리밍 프로토콜 기술 검증, CRI P0·P1 RPC, pause 없는 샌드박스, CNI 실행기, kubelet 감독·설정 생성·TLS 부트스트랩, 통계 RPC, 적합성 테스트 환경
- **산출물**: 표준 클러스터에 합류하는 워커 노드 이미지
- **완료 기준 (G2)**: 노드 Ready, critest 95% 이상 통과(나머지는 사유 기록), kubectl logs·exec·port-forward 동작, Deployment·Service·DaemonSet·Job 샘플 정상, 적합성 테스트 통과율 측정
- **critest 판정 범위**: v1.37.0 기본 검증 137개에서 최소 131개 성공으로 판정합니다. 업스트림 기본 제외 벤치마크 5개는 별도로 집계하고, 실패·건너뜀·미실행을 모두 보고합니다. 기존 계획의 범위 밖 기능은 실제 시험에 필요한 경우 Phase 3에 추가하고 기능별 설계를 승인합니다([ADR-022](adr/022-G2-CRI-적합성-범위.md)).
- **시험 클러스터**: Ubuntu kubeadm 컨트롤 플레인(3GB) + NokOS 워커 1대(2GB), 쿠버네티스 1.37.4, CNI는 flannel(Talos 기본값과 같음), kube-proxy는 nftables 모드입니다. critest는 클러스터 없이 시험 VM 한 대에서, 적합성 테스트는 hydrophone으로 수동 실행합니다(#94 결정 6·7).
- **Talos 기준값**: 부팅, 합류 시간, 유휴 메모리, Pod 100개 메모리를 Phase 3 끝의 선택 작업(3.17)으로 미리 10회씩 잽니다. 30회 측정과 결론은 Phase 5에서 합니다(#94 결정 11).

### Phase 4 · 불변 OS, 업데이트, 보안 (v0.4)

- **작업**: A/B 파티션, dm-verity, UKI와 Secure Boot 서명, 부팅 평가와 자동 롤백, OCI 아티팩트 기반 업데이트, 관리 API 권한·감사 로그, 커널 lockdown, SBOM·서명 릴리스
- **완료 기준**: A→B→A 업데이트 반복 성공, 손상된 이미지나 부팅 실패 시 자동 롤백, rootfs 변조 시 부팅 거부, 업데이트 중 전원 차단 시험 통과

### Phase 5 · 성능 최적화 1차와 비교 벤치마크 (v0.5)

- **작업**: 벤치마크 하네스 정식화, 비교 대상 기준값 측정, 트레이스로 병목 분석, 최적화(병렬 init, 커널 부팅 시간, initramfs 제거, erofs 스냅샷, 이미지 사전 적재, 할당기, GetContainerEvents 기반 상태 보고), 결과 보고서
- **완료 기준 (G3)**: KPI 1~6 측정 완료, Talos 대비 최소 3개 지표 우위, 재현 스크립트 공개
- **G3 결정**: 결과에 따라 계속 진행, 특화 방향 조정, 범위 축소 중 하나를 고릅니다.

### Phase 6 · 네이티브 노드 에이전트 (v0.6~v0.8)

- **v0.6**: 노드 등록, Lease, Pod 생명주기, 기본 볼륨, 프로브 (taint된 노드에서 제한 운영)
- **v0.7**: kubelet API(로그, exec, stats), 자원 관리와 축출, 정적 Pod, GC
- **v0.8**: 적합성 테스트 범위 확대, 호환 모드 대비 성능 비교, kubelet이 없는 이미지 변형
- **완료 기준**: 정의한 적합성 범위 전부 통과, 호환 모드 대비 메모리·기동 지표 개선

### Phase 7 · 특화 프로필 (v0.9)

- **작업**: 프로필 하나를 골라 구현합니다. 지연 민감 프로필은 sched_ext 기반 Pod QoS 인지 스케줄러, CPU 격리, IRQ 친화도를 다룹니다. GPU 추론 프로필은 드라이버 확장, CDI·DRA, 모델 로딩 최적화를, 고밀도 프로필은 Pod당 오버헤드 최소화와 노드당 Pod 한도 확대 검증을 다룹니다.
- **완료 기준**: 해당 프로필 벤치마크에서 범용 OS 대비 우위 수치 확보

### Phase 8 · v1.0 출시 준비

- **작업**: 설치 도구와 클라우드 이미지, 운영 문서, 업그레이드 보장 정책, 외부 보안 점검, 장기 지원 정책, 릴리스 자동화 마무리
- **완료 기준 (G4)**: 외부 사용자가 문서만으로 클러스터 구성과 업데이트 가능, 알려진 치명적 결함 0건

## 10. 착수 단계 상세 작업 (WBS)

Phase 0은 약 15인일, Phase 1은 약 44인일입니다. 2명이면 순수 작업으로 약 6주이고, 로드맵의 두 단계 기간(약 2.5개월)과의 차이는 조사·디버깅·리뷰를 위한 여유입니다.

### Phase 0 · 준비

| ID | 작업 | 산출물 | 공수(인일) | 선행 |
|---|---|---|---|---|
| 0.1 | 저장소·워크스페이스 생성, 라이선스 적용 | Cargo 워크스페이스, LICENSE | 1 | - |
| 0.2 | 빌더 컨테이너 (툴체인·도구 버전 고정) | 빌더 이미지 | 2 | 0.1 |
| 0.3 | xtask 뼈대 (build, vm) | xtask 크레이트 | 2 | 0.1 |
| 0.4 | CI 파이프라인 (PR 검사) | CI 워크플로 | 2 | 0.2 |
| 0.5 | ADR 템플릿과 초기 ADR 확정 | docs/adr | 3 | - |
| 0.6 | nok-telemetry 뼈대 (tracing, 메트릭 레지스트리) | 크레이트 | 2 | 0.1 |
| 0.7 | 테스트 클러스터 스크립트 (컨트롤 플레인 VM) | xtask cluster | 3 | 0.3 |

### Phase 1 · 부팅 가능한 최소 OS

| ID | 작업 | 산출물 | 공수(인일) | 선행 |
|---|---|---|---|---|
| 1.1 | 커널 설정 조각(virt)과 빌드 자동화 | kernel/, xtask kernel | 4 | 0.2 |
| 1.2 | nok-init: 마운트, 콘솔, kmsg 로그 | 부팅 후 init 동작 | 3 | 1.1 |
| 1.3 | nok-init: 서비스 감독, 백오프, 좀비 회수 | 감독 루프 | 4 | 1.2 |
| 1.4 | nok-init: 종료·재부팅 순서 | 종료 경로 | 2 | 1.3 |
| 1.5 | nok-config: 머신 설정 스키마와 로드(커맨드라인, 설정 드라이브) | 스키마, 검증기 | 4 | 0.1 |
| 1.6 | nok-net: DHCPv4, 정적 IP, DNS | 노드 네트워크 | 5 | 1.2 |
| 1.7 | SNTP 시간 동기화 | 시간 동기 | 2 | 1.6 |
| 1.8 | STATE 파티션 자동 생성·확장·마운트 | /var 영속화 | 3 | 1.2 |
| 1.9 | rootfs 조립, erofs 이미지, GPT 디스크 | xtask rootfs, xtask disk | 4 | 1.1 |
| 1.10 | nokd 뼈대와 관리 API 최소판(버전, 로그, 재부팅), mTLS | gRPC 서버 | 5 | 1.3 |
| 1.11 | nokctl 최소판 | CLI | 2 | 1.10 |
| 1.12 | 부팅 단계 계측과 조회 API | 부팅 타임라인 | 2 | 0.6, 1.10 |
| 1.13 | VM 통합 테스트 (부팅 100회 반복 등) | tests/ | 3 | 1.9 |
| 1.14 | 빌드·실행 가이드 문서 | docs/ | 1 | 전체 |

임계 경로는 1.1 → 1.2 → 1.3 → 1.10 → 1.11입니다. 커널 설정(1.1)이 늦어지면 뒤 작업이 모두 밀리므로, 첫 주에 배포판 커널로 nok-init를 먼저 띄워 보는 우회로를 열어 둡니다.

### Phase 2 · 컨테이너 런타임 내장

Phase 2는 약 51인일입니다. 이슈 #52에서 승인했습니다. ✅는 끝난 작업이고, 괄호 안은 PR입니다.

| ID | 작업 | 산출물 | 공수(인일) | 선행 |
|---|---|---|---|---|
| 2.1 | ✅ ADR-004 프로토타입 비교와 결정 (#53, #54) | 비교 보고서, ADR-004 승인 | 5 | - |
| 2.2 | ✅ 커널 설정 보강(`CONFIG_KEYS`, `CONFIG_BLK_DEV_THROTTLING`)과 컨테이너 기능 검사 (#86) | kernel/, VM 시험 | 1 | - |
| 2.3 | ✅ nok-init: 종료 코드 보관, fd 보관소, nokd 클라이언트 (#60) | nok-init, nok-runtime vault, ADR-016 | 5 | ADR-016 |
| 2.4 | ✅ nok-image: 이미지 참조·매니페스트·인덱스 파서, 콘텐츠 저장소(다이제스트 검증) (#67) | nok-image | 4 | - |
| 2.5 | ✅ nok-image: 레지스트리 클라이언트(토큰·기본 인증, 미러, 재시도, 레이어 동시 다운로드) (#71) | nok-image | 4 | 2.4 |
| 2.6 | ✅ tar 레이어 해제(경로 탈출·화이트아웃·압축 폭탄 방어)와 overlayfs 스냅샷 (#76) | nok-image | 4 | 2.4 |
| 2.7 | ✅ 퍼징 대상(매니페스트, tar, 보관소 메시지)과 서버 퍼징 워크플로(6시간 × 4) (#80, 회차 실행 #90) | fuzz/, 워크플로 | 2 | 2.4, 2.6 |
| 2.8 | ✅ nok-runtime: 컨테이너 생성·시작·정지·삭제 (#58) | nok-runtime | 5 | 2.1 |
| 2.9 | ✅ cgroup v2: 메모리·CPU·pids 제한, 통계 읽기 (#72) | nok-runtime | 3 | 2.8 |
| 2.10 | ✅ 보안 기본값: seccomp RuntimeDefault, 최소 capability, no_new_privs, /proc·/sys 마스킹 (#75) | nok-runtime | 3 | 2.8 |
| 2.11 | ✅ 감독: subreaper, pidfd, 상태 영속화(`/run/nok/state`), nokd 재시작 복구 (#79) | nok-runtime, nokd | 5 | 2.3, 2.8 |
| 2.12 | ✅ CRI 로그 형식(`/var/log/pods`), 크기 회전 (#83) | nok-runtime | 2 | 2.11 |
| 2.13 | ✅ 관리 API와 `nokctl run/ps/stop/rm/logs/pull` (디버그용, admin 권한) (#84) | nok-api, nokd, nokctl | 3 | 2.5, 2.8 |
| 2.14 | VM 통합 시험: ✅ nginx·redis·postgres, 제한, nokd 강제 종료 (#89), ✅ 퍼징 24시간 무충돌 (#90) | kvm.yml 사례 | 4 | 2.7, 2.9~2.13 |
| 2.15 | ✅ 가이드·개발 문서 (#91) | docs/ | 1 | 전체 |

임계 경로는 2.1 → 2.8 → 2.11 → 2.12 → 2.14입니다. 이미지 갈래(2.4 → 2.5·2.6 → 2.7), 2.3, 2.2는 함께 진행할 수 있습니다.

### Phase 3 · CRI 서버와 kubelet 연동

Phase 3는 약 66.5인일입니다(3.17을 빼면 63.5). 이슈 #94에서 승인했습니다.

| ID | 작업 | 산출물 | 공수(인일) | 선행 |
|---|---|---|---|---|
| 3.1 | CRI proto 가져오기, `nok-cri` 뼈대: `/run/nok/cri.sock` gRPC 서버, `Version`·`Status`·`RuntimeConfig` | nok-cri, xtask proto | 2 | - |
| 3.2 | 스트리밍 기술 검증: SPDY/3.1 일부, remotecommand, portforward | 검증 보고서, ADR-018 | 4 | - |
| 3.3 | kubelet 정적 빌드 검증: 소스에서 `CGO_ENABLED=0` 빌드, 크기, VM 실행, kubelet이 실행하는 외부 명령 | 검증 보고서, ADR-019 | 2 | - |
| 3.4 | 노드 호스트 환경: 쓰기 가능한 호스트 경로, `/var/lib/kubelet` 전파, `mount` 도우미, machine-id·os-release, 커널 옵션 | nok-init, nokd, rootfs, kernel/ | 3 | 3.3 |
| 3.5 | pause 없는 샌드박스: namespace 고정, 호스트 이름, sysctl, Pod cgroup, host 모드, 샌드박스 RPC, 재시작 복구 | nok-runtime, nok-cri | 5 | 3.1 |
| 3.6 | CNI 실행기(스펙 1.1)와 bridge·host-local·portmap | nok-net, rootfs | 5 | 3.4 |
| 3.7 | 이미지 RPC: `PullImage`, `ImageStatus`, `ListImages`, `RemoveImage`, `ImageFsInfo` | nok-cri, nok-image | 3 | 3.1 |
| 3.8 | 컨테이너 RPC와 CRI 설정 → 런타임 설정 변환, 샌드박스 합류, 로그 경로 | nok-cri, nok-runtime | 6 | 3.5 |
| 3.9 | kubelet 통합: rootfs, 머신 설정의 합류 항목, KubeletConfiguration, nok-init 감독, TLS 부트스트랩 | nok-config, nokd, nok-init, xtask | 5 | 3.1, 3.3, 3.4 |
| 3.10 | 시험 클러스터에 NokOS 워커, flannel, 노드 Ready | xtask cluster, kvm.yml | 4 | 3.6~3.9 |
| 3.11 | 스트리밍 구현: `ExecSync`, `Exec`, `Attach`, `PortForward` | nok-cri, nok-runtime | 7 | 3.2, 3.8 |
| 3.12 | 통계·자원·로그 RPC | nok-cri | 3 | 3.8 |
| 3.13 | 퍼징·단위 시험: CRI 요청 변환, CNI 설정·결과 | fuzz/, 시험 | 2 | 3.6, 3.8 |
| 3.14 | critest 환경과 통과율 95% 이상 | xtask, kvm.yml, 보고서 | 5 | 3.11, 3.12 |
| 3.15 | 클러스터 시험: `kubectl logs·exec·port-forward`, 샘플 워크로드, nokd·kubelet 강제 종료 | tests/cluster, xtask | 3 | 3.10, 3.11 |
| 3.16 | 적합성 테스트 통과율 측정(hydrophone) | 워크플로, 보고서 | 3 | 3.15 |
| 3.17 | (선택) Talos 기준값 측정 | bench/, 보고서 | 3 | 3.10 |
| 3.18 | 가이드·개발 문서, Phase 3 점검표 | docs/ | 1.5 | 전체 |

임계 경로는 3.1 → 3.5 → 3.8 → 3.11 → 3.15 → 3.16 → 3.18입니다. CRI 본체(3.1 → 3.5 → 3.7 → 3.8 → 3.12 → 3.13 → 3.14)와 검증·노드·통합(3.2 → 3.3 → 3.4 → 3.6 → 3.9 → 3.10 → 3.11)을 함께 진행할 수 있습니다.

일정이 모자라면 3.17(Talos 측정), shareProcessNamespace, tty attach와 창 크기, `UpdateRuntimeConfig`·`ReopenContainerLog`의 완성도 순으로 줄입니다. #42(k3s 서버 합류)는 G2 뒤 선택 작업이고, #34(SNTP)와 #47(OVMF)은 Phase 4에서 다룹니다.

## 11. 일정과 인력 계획

2~3명 기준으로 MVP(쿠버네티스 워커 노드)까지 약 7개월, v1.0까지 약 18개월을 잡습니다. 1인 개발이면 대략 두 배를 예상하고, 아래 축소안을 적용합니다. 단계별 일정은 9장의 로드맵 그림에 있습니다.

### 역할

| 역할 | 책임 | 집중 시기 |
|---|---|---|
| OS·커널 엔지니어 | 커널 설정, 부팅, nok-init, 이미지 빌드, 업데이트, Secure Boot | Phase 0~4 |
| Rust 시스템 엔지니어 | 런타임, 이미지, CRI, 네트워크, 성능 최적화 | Phase 2~5 |
| 쿠버네티스 엔지니어 | kubelet 연동, 적합성 테스트, 네이티브 에이전트, 업그레이드 컨트롤러 | Phase 3, 6 |
| 보안·인프라 (파트타임) | 위협 모델, 공급망, CI 인프라, 벤치마크 장비 | 전 기간 |

### 1인 개발 축소안

- Phase 4의 Secure Boot와 TPM은 v1.0 직전으로 미루고, A/B 업데이트와 롤백만 먼저 합니다.
- 비교 벤치마크는 Talos 하나만 기준으로 삼습니다.
- Phase 6은 P0 기능까지만, Phase 7은 프로필 하나만 합니다.
- arm64와 클라우드 이미지는 v1.0 이후로 미룹니다.

### 필요한 인프라

| 항목 | 용도 | 필요 시점 |
|---|---|---|
| KVM 개발 서버 또는 워크스테이션 | 빌드, VM 테스트, 테스트 클러스터 | Phase 0 |
| KVM 가능한 CI 러너 | VM 통합 테스트 자동화 | Phase 1 |
| 벤치마크 전용 베어메탈 1~2대 | 잡음 없는 성능 측정 | Phase 5 (야간 회귀는 더 일찍) |
| 클라우드 계정 | 2차 플랫폼 검증 | Phase 6 |
| HSM 또는 클라우드 KMS | 릴리스 서명 키 보관 | Phase 4 |

### 진행 방식

- 2주 단위 스프린트로 진행하고, 스프린트마다 동작하는 이미지를 하나씩 남깁니다.
- 단계가 끝날 때마다 게이트 리뷰를 열어 완료 기준을 점검하고 다음 단계 범위를 조정합니다.
- Phase 5부터는 매주 성능 지표를 검토합니다.

## 12. 테스트·검증 전략

테스트는 단위, VM 통합, 쿠버네티스 호환, 장애 주입, 성능 회귀 다섯 층으로 쌓고, 각 단계의 완료 기준에 연결합니다.

| 층 | 도구 | 대상 | 주기 |
|---|---|---|---|
| 단위·속성 | cargo-nextest, proptest | 설정 파서, 상태 머신, cgroup 계산, CRI 변환 | 매 PR |
| 퍼징 | cargo-fuzz | OCI 매니페스트, tar 압축 해제, 머신 설정, CRI 요청, 관리 API 입력 | 야간 (코퍼스 누적) |
| unsafe 검증 | miri, 사람 리뷰어 1명 승인 + 다른 AI 리뷰 1회 | unsafe 블록 | 매 PR |
| VM 통합 | QEMU + `cargo xtask test vm` | 부팅, 감독, 네트워크, 업데이트 | 매 PR(영역별) + 야간 |
| CRI 호환 | critest, crictl | CRI 전체 RPC | Phase 3부터 매 PR + 야간 |
| 쿠버네티스 호환 | Sonobuoy 또는 Hydrophone(적합성), 노드 e2e | 클러스터 수준 동작 | 야간, 릴리스 |
| 생태계 호환 | 대표 DaemonSet 매트릭스 (Cilium, Calico, node-exporter, Fluent Bit, CSI 드라이버) | 실제 운영 구성 | 릴리스 |
| 장애 주입 | 자체 카오스 스크립트 | nokd 강제 종료, 업데이트 중 전원 차단, 디스크 가득 참, 네트워크 단절, 시간 역행 | 야간 |
| 성능 회귀 | bench 하네스 | KPI 1~6 | 야간, 5% 이상 악화 시 경보 |
| 보안 | 컨테이너 탈출 점검 도구, CIS 벤치마크 항목 점검, 외부 점검(v1.0 전) | 격리, 설정 | 릴리스 |

- 생태계 호환 매트릭스는 Phase 3부터 만듭니다. 많은 DaemonSet과 CSI 드라이버가 호스트의 쉘, 특정 경로(`/etc/os-release` 등), 커널 기능(iSCSI, NFS)을 기대하기 때문입니다.
- 장애 주입 중 "nokd 강제 종료 후 컨테이너·로그 유지"와 "업데이트 중 전원 차단 후 자동 복구"는 Phase 2와 Phase 4의 완료 기준입니다.
- 테스트가 실패한 빌드는 릴리스 채널에 올라가지 않습니다.

## 13. 리스크와 대응

가장 큰 리스크는 kubelet 재구현 범위와 장기 보안 유지 부담입니다. 둘 다 호환 모드를 끝까지 유지하고 지원 범위를 좁히는 것으로 대응합니다. 표는 영향이 큰 순서입니다.

| # | 리스크 | 가능성 | 영향 | 대응 |
|---|---|---|---|---|
| 1 | kubelet 재구현 범위가 계속 커짐 | 높음 | 높음 | 호환 모드 유지, P0 기능부터 구현, taint로 워크로드 제한, 적합성 테스트로 범위 관리 |
| 2 | 보안 패치 유지 부담 | 높음 | 높음 | 커널 LTS 추적 자동화, 의존성 최소화, Phase 4에서 보안 릴리스 절차 확립 |
| 3 | 기대보다 작은 성능 이득 | 중간 | 높음 | 계측을 처음부터 내장, G3 게이트에서 측정 후 특화 방향 조정 |
| 4 | PID 1 결함으로 커널 패닉 | 중간 | 높음 | init 최소화, 패닉 금지 정책, 퍼징·장애 주입, 기능은 nokd로 위임 |
| 5 | shim 제거 후 컨테이너 생존성 문제 | 중간 | 높음 | 재부모화·종료 코드 보관·fd 보관소 설계, nokd 강제 종료 시험을 완료 기준에 포함 |
| 6 | 인력·일정 부족 | 중간 | 높음 | 게이트마다 범위 재조정, 1인 개발 축소안 적용 |
| 7 | 생태계 호환 문제 (CNI, CSI, 모니터링 DaemonSet) | 높음 | 중간 | 호환 매트릭스 조기 구축, 필요한 커널 기능과 호스트 경로 제공 |
| 8 | 쿠버네티스 버전 변화 추적 | 높음 | 중간 | 최신 마이너 3개로 지원 한정, 업스트림 변경 모니터링 담당 지정 |
| 9 | CRI 스트리밍 프로토콜 복잡성 | 중간 | 중간 | Phase 3 전 기술 검증, containerd·CRI-O 구현 참고 |
| 10 | 하드웨어 드라이버 부족 | 중간 | 중간 | virtio 우선, 하드웨어 프로필 단위로 확장 |
| 11 | 라이선스 문제 (커널 GPL, eBPF GPL 헬퍼, Go 바이너리 동봉) | 낮음 | 중간 | 유저스페이스 Apache-2.0, eBPF 이중 라이선스, 법률 검토 |
| 12 | musl 기본 할당기 성능 저하 | 높음 | 낮음 | mimalloc 또는 jemalloc 기본 적용, 벤치마크로 확인 |

## 14. 주요 설계 결정 (ADR)

아래 13건 중 12건은 Phase 0에서 승인했습니다(2026-12-03). ADR-004는 Phase 2 초에 프로토타입으로 비교한 뒤 승인했습니다(2026-12-11).

| ADR | 주제 | 제안 | 검토한 대안 |
|---|---|---|---|
| 001 | 언어·빌드 | Rust stable, musl 정적 링크, mimalloc 또는 jemalloc | glibc 동적 링크 |
| 002 | 프로세스 모델 | 최소 PID 1(nok-init)과 재시작 가능한 nokd를 분리, 별도 바이너리 | 모든 기능을 PID 1 하나에 |
| 003 | cgroup | v2 전용, cgroupfs 드라이버, systemd 미사용 | systemd cgroup 드라이버 |
| 004 | OCI 런타임 | 필요한 부분만 직접 구현 | youki libcontainer 활용 |
| 005 | 이미지 스냅샷 | 1단계 overlayfs, 2단계 erofs 직접 마운트와 지연 로딩 | 처음부터 erofs |
| 006 | Pod 샌드박스 | pause 컨테이너 제거(namespace 고정), PID 공유 Pod만 초소형 pod-init | pause 컨테이너 유지 |
| 007 | 컨테이너 감독 | Pod별 shim 제거: subreaper, PID 1 종료 코드 보관, fd 보관소 | Pod별 경량 감시 프로세스 |
| 008 | Pod 네트워크 | CNI 호환 우선, 네이티브 netlink·eBPF는 Phase 5 이후 | 처음부터 네이티브 |
| 009 | 노드 에이전트 | 호환 모드(kubelet)에서 네이티브 모드(nok-agent)로 단계 전환, taint로 분리 | 처음부터 재구현 |
| 010 | 부팅·업데이트 | UKI, A/B 파티션, erofs, dm-verity, 부팅 횟수 평가 | 패키지 기반 업데이트 |
| 011 | 관리 방식 | 쉘·SSH 없음, gRPC mTLS 관리 API, 감사되는 디버그 컨테이너 | SSH 허용 |
| 012 | 제품 범위 | v1.0까지 워커 노드 전용 | 컨트롤 플레인 포함 |
| 013 | 라이선스 | 유저스페이스 Apache-2.0, eBPF 프로그램은 GPL 호환 이중 라이선스 | MIT 단독, 비공개 |

ADR은 한 건에 한 파일(`docs/adr/NNN-제목.md`)로 두고, 배경·결정·대안·결과를 적습니다. 바뀐 결정은 새 ADR로 기존 ADR을 대체합니다.

## 15. 미결정 사항과 다음 단계

착수 전에 아래 일곱 가지를 정해야 합니다. 정해지면 곧바로 Phase 0을 시작할 수 있습니다.

- **특화 워크로드 프로필**: 고밀도·빠른 확장, GPU 추론, 지연 민감 중 1차 대상
- **2차 대상 플랫폼**: 어느 퍼블릭 클라우드(국내 클라우드 포함) 또는 어떤 베어메탈
- **오픈소스 공개 시점** (라이선스는 ADR-013에서 Apache-2.0으로 결정)
- **팀 규모와 일정**: 1인 개발인지 2~3인 팀인지
- **arm64 지원 시점**
- **프로젝트 정식 이름** (상표와 도메인 확인)
- **기술 세부 사항 최신화**: 크레이트 이름과 유지보수 상태, 커널 옵션, CRI API 목록은 작성 시점 지식 기준이므로 착수 때 공식 문서로 다시 확인

### 다음 단계

1. 위 결정 사항을 정리합니다 (약 1주).
2. Phase 0을 시작해 저장소, CI, ADR을 확정합니다.
3. Phase 1 WBS(10장)를 2주 단위로 진행하며 진척을 점검합니다.
4. Phase 1이 끝나면 G1 게이트 리뷰로 다음 단계 범위를 조정합니다.

---

## 부록 A. 관리 웹 콘솔

노드는 데이터와 명령을 처리하는 관리 API만 갖고, 웹 UI는 노드 밖의 별도 콘솔로 만듭니다. Proxmox처럼 웹에서 노드와 컨테이너를 관리하는 경험을 주면서, 노드 성능과 "쉘·웹 서버 없는 노드"라는 보안 원칙을 함께 지키기 위해서입니다.

> 📊 **그림: 관리 웹 콘솔 구조 · 노드는 API만, UI는 바깥에** (원본 PDF 25쪽 참고)

### 역할 분리

| 구성 요소 | 가진 것 | 하는 일 |
|---|---|---|
| 노드 관리 API (nokd) | 노드 상태, 이미지, 로그, 메트릭, 부팅 타임라인, 업데이트 상태 | 조회 응답, 명령 실행(재부팅, 업데이트, 이미지 정리, 설정 변경) |
| 쿠버네티스 API 서버 | Pod, Deployment, Service 등 워크로드 상태 | 워크로드 조회와 변경 |
| 관리 웹 콘솔 | 원칙적으로 상태 없음 (짧은 캐시만) | 두 API를 모아 한 화면에 표시, 브라우저 요청을 API 호출로 변환 |
| nokctl | 없음 | 콘솔과 같은 API를 쓰는 CLI |

### 설계 원칙

- 콘솔이 멈추거나 지워져도 노드와 컨테이너는 영향을 받지 않습니다. 같은 작업을 nokctl로도 할 수 있습니다.
- 콘솔은 클러스터 안의 Pod 하나 또는 별도 관리 서버로 배포합니다. 여러 개를 띄워도 데이터가 어긋나지 않습니다.
- 브라우저는 gRPC를 직접 쓰기 어려우므로, 콘솔 서버가 gRPC를 HTTP/JSON과 WebSocket으로 바꿔 줍니다.
- 관리 API는 처음부터 버전(v1, v2)을 붙여 문서화합니다. API가 제품의 경계가 되어 Grafana나 사내 포털 같은 다른 도구도 붙일 수 있습니다.

### 성능 지침

- 폴링 대신 감시(watch)와 스트림으로 바뀐 부분만 받습니다.
- 메트릭은 nokd가 이미 수집하는 값을 재사용하고, 콘솔 때문에 새로 수집하지 않습니다.
- 로그와 실시간 그래프 스트림은 사용자별 개수와 유지 시간을 제한합니다.
- 클러스터 전체 정보를 모으는 일은 노드가 아니라 콘솔이 합니다.

### 보안

- 콘솔 로그인은 SSO(OIDC)로 하고, 콘솔에서 노드로의 호출은 콘솔 전용 클라이언트 인증서(mTLS)와 관리 API 권한 단계(읽기, 운영, 관리)를 따릅니다.
- 위험한 명령(재부팅, 업데이트, 디버그 컨테이너)은 확인 단계를 거치고 감사 로그에 남깁니다.
- 선택 기능으로 노드 자체에 읽기 전용 초경량 상태 페이지를 켤 수 있게 하되, 기본값은 꺼 둡니다.

### 화면 우선순위

쿠버네티스 워크로드 화면은 Headlamp 같은 기존 대시보드를 참고하거나 확장하고, 이 OS만의 화면에 집중합니다.

1. 노드 목록과 상태 (OS 버전, 업데이트 상태, 부팅 슬롯)
2. 부팅 타임라인과 성능 지표 (3장 KPI 1~6)
3. 이미지·스냅샷 상태와 정리
4. 노드 업데이트와 롤백 (여러 노드 순차 실행)
5. 로그 조회와 진단 번들 다운로드

### 로드맵 위치

- **Phase 4**: 관리 API v1 확정(버전 관리, 문서화), 콘솔용 클라이언트 인증서 발급 흐름
- **Phase 6**: 콘솔 MVP(노드 목록, 상태, 로그, 업데이트), 읽기 기능부터
- **Phase 8**: 쿠버네티스 화면 통합, SSO, 감사 로그 화면
