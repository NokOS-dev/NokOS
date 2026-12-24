# ADR-026: Pod PID namespace 공유

- 상태: 설계, 격리 VM 검증, 1차 내부 도우미 구현 승인됨. 실제 CRI 연결과 롤아웃은 후속 검증 대상.
- 날짜: 2026-12-24
- 결정자: hp657 ([설계·기술 검증 승인](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8036087497) · [1차 구현 승인](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8040932176))

## 배경

cri-tools v1.37.0 실측에서 PodPID, HostIpc true/false, HostNetwork true/false, host network port-forward 6건이 모두 `RunPodSandbox`의 PID POD 거부에서 끝났다. IPC·네트워크 동작까지 도달한 사례는 없었다. [#134](https://github.com/NokOS-dev/NokOS/issues/134) · [기준 실행](https://github.com/NokOS-dev/NokOS/actions/runs/51304797468)

[ADR-006](006-Pod-샌드박스.md)은 net·IPC·UTS를 nsfs bind mount로 고정하고 공유 PID namespace에만 pod-init을 두기로 했다. [ADR-007](007-컨테이너-감독.md)과 [ADR-016](016-nok-init-보관소-프로토콜.md)은 노드 PID 1인 nok-init과 재시작 가능한 nokd 사이의 감독·복구 계약을 정한다.

## 고려한 선택지

1. **명시적 PID POD에만 pod-init.** 기존 `nokd runtime-init`의 샌드박스 도우미에 모드를 추가해 PID 1을 한 개 두고, 다른 모드의 프로세스 수는 그대로 유지한다. 공유 Pod에는 별도 수명 관리와 복구가 필요하다.
2. **PID POD 거부 유지.** 현재 동작을 계속하며 G2에서 해당 6건은 실패한다.
3. **모든 Pod에 pause/init 도입.** 수명 모델을 하나로 만들 수 있으나 일반 Pod에도 프로세스와 자원 비용이 생긴다.

## 결정

선택지 1을 독립 시험 프로세스로 검증했고, 1차 구현에서 내부 도우미의 생성·인계·정지·정리를 추가한다. 호스트 PID를 쓰는 NODE와 컨테이너마다 PID namespace를 만드는 CONTAINER는 각자의 기존 경계를 따른다. 1차 구현 동안 CRI는 PID POD를 계속 거부한다.

아래는 공유 PID 샌드박스의 전체 수명 계약이다. 첫 PR은 인계 및 정리 상태와 내부 도우미를 구현한다. 실제 nokd 재시작 복구와 컨테이너 합류는 후속 PR에서 검증한다. [1차 구현 제안](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8039984411)

### 구성과 격리 경계

- 공유 PID namespace에는 PID 1인 pod-init 하나를 둔다. 일반 workload를 실행하지 않고, 자신에게 재부모화된 자식의 종료 상태를 회수한다. 컨테이너의 주 프로세스에 대한 nokd의 감독과 노드 nok-init의 종료 기록은 기존 계약을 따른다. 두 종류의 PID 1을 별개로 취급한다.
- pod-init은 Pod cgroup 아래 **전용 자식 cgroup**에 넣고, PID·메모리 사용량을 해당 cgroup에서 제한·계측하며 상위 Pod의 예산에도 포함한다. 각 workload는 기존과 같이 자체 컨테이너 cgroup을 쓴다. 컨테이너 단독 stop의 `cgroup.kill`은 대상 컨테이너 cgroup에만 적용돼야 한다. 같은 Pod의 다른 컨테이너와 pod-init, 상위 Pod cgroup은 단독 stop의 대상에서 제외한다.
- PID pin은 런타임 전용 private 마운트 아래에 두고 workload에 넘기는 fd나 마운트에 넣지 않는다. 합류는 신뢰된 전용 도우미에서 처리한다. `setns(CLONE_NEWPID)`는 후속 자식의 PID namespace만 지정한다. 도우미가 pin을 검사하고 PID namespace를 지정한 후 mount namespace를 준비한다. 자식은 대상 PID namespace에 태어난 뒤 그 관점으로 procfs를 마운트한다. 기존 capability, seccomp, AppArmor, 마운트 보호를 적용한 뒤 workload를 실행한다. [setns(2)](https://man7.org/linux/man-pages/man2/setns.2.html) · [pid_namespaces(7)](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)

### 생성, 종료, 롤백

1. 샌드박스 세대별 생성·정지 상태를 직렬화한다. 생성 중 상태를 먼저 기록하고 Pod cgroup과 필요한 net·IPC·UTS 자원을 준비한다. 부분 성공한 단계의 소유권을 남겨 재시도나 재시작이 정리를 이어갈 수 있게 한다.
2. 전용 cgroup에서 pod-init을 시작한다. 자식이 자기 namespace의 PID 1이며 회수 준비를 끝냈다는 응답, 호스트 PID·시작 시각, PID namespace inode와 pin을 확인한다. namespace 장치 번호와 inode를 함께 대조하고 CNI 설정 등 샌드박스 준비가 모두 끝난 뒤에 Ready를 게시한다. pin과 PID 1의 생존을 사용할 때마다 확인하고, Create·Start·Exec와 동시 Stop·Remove가 겹쳐도 정지 중인 세대로의 합류를 막는다.
3. 정상 종료는 먼저 NotReady 및 합류 차단, 컨테이너 종료와 회수, pod-init 종료와 회수 순으로 처리한다. CNI DEL에 필요한 netns를 유지한 채 네트워크를 정리하고 PID·net·IPC·UTS pin, 자식 및 Pod cgroup, 상태를 해제한다.
4. 게시 전 실패는 성공한 단계만 역순으로 되돌린다. 정리 중 오류나 nokd 종료가 끼면 해당 세대를 NotReady로 유지하고, 송신한 신호와 정리 대상의 신원을 확인하며 같은 정리를 다시 적용한다. CNI DEL에 필요한 자원은 DEL이 끝날 때까지 보존한다.

### 재시작과 pod-init 사망

- nokd 재시작 시 새 합류를 열기 전에 상태와 가능한 [ADR-016](016-nok-init-보관소-프로토콜.md) 종료 기록을 맞춘다. 살아 있는 대상으로 pidfd를 먼저 열고 호스트 PID·시작 시각, 프로세스와 pin의 namespace 장치·inode, 샌드박스 세대를 대조한다. PID 또는 pin만으로 신원을 판단하지 않는다. 종료 기록이 누락되거나 일치하는 살아 있는 PID 1을 확인할 수 없으면 해당 샌드박스는 NotReady로 둔다.
- PID 1의 OOM, 비정상 종료, 외부 SIGKILL로 공유 PID namespace가 죽으면 net·IPC pin이나 CNI 상태가 살아 있어도 즉시 Sandbox NotReady로 전환하고 신규 합류를 막는다. 커널은 기존 멤버를 종료하며, pin이 남아 있어도 후속 fork는 실패한다. 같은 세대의 PID 1만 재기동하는 대신, 정리 후 새 샌드박스 세대로 다시 생성한다. [pid_namespaces(7)](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)

## 결과

### 격리 VM 기술 검증

기술 검증 PR #149에서 기존 `cargo xtask test vm --timeout-secs 120`의 `runtime` 부팅으로 시험 전용 fixture를 실행했다. 커밋 `7bdcf36`에서 다음 다섯 마커와 부팅 28종, 별도 NRI 수명주기 검증을 확인했다. [검증 기록](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8039434033) · [원본 콘솔](https://github.com/NokOS-dev/NokOS/actions/runs/51616618025/artifacts/17784380966)

| 콘솔 마커 (`runtime-check:` 뒤) | 확인하는 동작 |
|---|---|
| `pod PID init and pins ok` | 두 자식 PID namespace 각각의 실제 PID 1, 호스트와 다른 신원, private nsfs pin |
| `pod PID join and isolation ok` | setns 호출자의 현재 namespace 유지, 후속 자식 합류, 자체 procfs에서 같은 namespace 멤버 관찰, 호스트 부모와 형제 namespace 격리 |
| `pod PID orphan reaped ok` | 안쪽 PID 1에 재부모화된 고아가 종료하고 같은 PID의 종료 상태가 회수됨 |
| `pod PID restart identity ok` | 대역 서비스 SIGKILL·재시작 뒤 같은 PID 1·pin·멤버를 pidfd 및 시작 시각으로 확인, 잘못된 시작 시각 거부, 다시 합류 |
| `pod PID exit and cleanup ok` | pod-init SIGKILL로 멤버 종료, 형제 PID 1 생존, nok-init의 일치하는 종료 기록, 죽은 namespace pin에서 새 자식 생성 실패, pin 마운트 해제 |

시험 프로세스는 실제 nok-init이 nokd 자리에 띄운 대역이다. SIGKILL은 이 대역을 재시작시켜 커널 동작과 nok-init 보관소의 종료 기록을 확인한다. 실제 nokd의 CRI 상태 복구, 운영 도우미의 권한 적용, 컨테이너 단독 stop, cgroup OOM 동작은 운영 구현 뒤 별도로 검증한다.

### 별도 운영 롤아웃

1. 내부 도우미의 생성·인계와 정지·정리를 먼저 검증한다. 이어 nokd 재시작 상태 복구 및 컨테이너 합류를 별도 PR로 연결한다. 준비 시간과 전용 cgroup 한도는 실제 VM 데이터와 함께 기록한다.
2. 실 NokOS VM에서 실제 nokd SIGKILL과 재시작, 생성 및 삭제 중단·재시도, 명시적 init OOM, 단독 컨테이너 stop의 영향 범위, pin·cgroup 누수를 확인한다. OOM은 시험 Pod의 전용 cgroup 안에서 일으키고 해당 cgroup의 `memory.events`와 종료·NotReady·합류 차단을 대조한다. net·IPC pin이 유지돼도 같은 결과여야 한다. NODE·CONTAINER의 기존 격리도 재검증한다.
3. 명시적 PID POD를 받는 시점은 별도 롤아웃으로 기록한다. #134의 6건과 고정 cri-tools v1.37.0 전체를 동일 조건에서 다시 실행한다. [ADR-022](022-G2-CRI-적합성-범위.md)의 분모 137개와 합격 기준 131개를 유지하고 실패·건너뜀·미실행을 각각 기록한다.

## 참고

- [#134 제안](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8017332816) · [#134 승인](https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8036087497)
- [개발 계획서](../plan.md) 4장, 5.2절, 5.3절, 9장
