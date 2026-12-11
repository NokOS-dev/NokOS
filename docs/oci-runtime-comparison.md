# OCI 런타임 후보 비교 (ADR-004, WBS 2.1)

ADR-004(OCI 런타임 구현)를 정하려고 두 후보를 프로토타입으로 만들어 서버 VM에서 비교한 결과입니다. 결정은 이 문서가 아니라 ADR-004에서 합니다.

- 조사와 계획: 이슈 #52
- 측정일: 2026-12-11
- 기준 커밋: main `4c08309`

## 1. 후보

| 후보 | 내용 |
|---|---|
| A. youki libcontainer | libcontainer 0.8.0을 nokd 안에서 라이브러리로 부름. `default-features = false, features = ["v2"]` |
| B. 직접 구현 | rustix(이미 사용)와 seccompiler로 Phase 2에 필요한 부분만 구현 |

**A의 seccomp 처리**
- libcontainer는 libseccomp(C 라이브러리)를 빼면 seccomp를 건너뛰고 경고만 남깁니다. musl 정적 빌드에서는 libseccomp를 쓸 수 없습니다.
- 그래서 실행 직전에 seccompiler 필터를 거는 `Executor`를 끼웠습니다. 필터는 B와 같습니다.

**B의 구조**
- nokd는 fork 뒤에 Rust 코드를 돌리지 않습니다.
- 대신 `std::process::Command`로 자기 자신을 다시 실행해 도우미(`nokd proto-init`)를 띄웁니다. 도우미는 스레드가 하나뿐입니다.
- 도우미가 하는 일:
  1. 컨테이너 cgroup에 들어감
  2. namespace 분리: mnt, pid, uts, ipc, net, cgroup
  3. fork
- 컨테이너 init이 하는 일:
  1. 마운트와 `pivot_root`
  2. 시작 신호를 기다림
  3. capability 축소, no_new_privs, seccomp
  4. exec
- 도우미가 끝나면 컨테이너 init은 subreaper인 nokd의 자식이 됩니다.

runc/crun 외부 바이너리는 비교 후보에서 빼고 동작 대조용으로만 쓰기로 했습니다(#52 결정 2).

## 2. 시험 방법

두 후보에 같은 시나리오를 돌렸습니다. 디스크 이미지를 UEFI로 부팅하고, nok-init가 띄운 nokd가 시나리오를 실행합니다.

| 단계 | 내용 |
|---|---|
| 1 | 컨테이너 안에서 pid, capability, no_new_privs, seccomp, 가린 경로, 읽기 전용 경로, cgroup을 확인 |
| 2 | `exit 7`로 끝나는 컨테이너의 종료 코드를 받음 |
| 3 | `memory.max` 32MiB에서 256MiB를 잡아 OOM으로 끝나는지 확인 |
| 4 | 생성 → 시작 → 첫 출력까지의 시간 30회 |
| 5 | 다른 스레드 4개가 계속 메모리를 할당하는 동안 컨테이너 200회 (tokio 멀티스레드 프로세스에서 fork가 안전한지) |
| 6 | 오래 도는 컨테이너를 띄우고 nokd를 SIGKILL. nok-init가 다시 띄운 nokd가 컨테이너 생존과 종료 코드를 확인 |

**공통 조건**
- 컨테이너 안 프로그램: nokd 바이너리 복사본의 시험용 모드
- 루트 파일시스템: `/run`의 tmpfs, 읽기 전용
- capability: Docker 기본값

**seccomp:** 시험용 필터입니다. `getpriority`를 포함한 시스템 콜 8개를 EPERM으로 막습니다.

**바이너리 크기:** 노트북에서 x86_64 musl release(stable 1.99)로 쟀습니다.

**unsafe 수:** 새로 컴파일되는 크레이트의 `src`에서 `unsafe` 단어 수를 셌습니다.

## 3. 결과

| 기준 | A: libcontainer | B: 직접 구현 |
|---|---|---|
| nokd 크기 (main 7,041,248 B, 공통 시나리오+seccompiler 7,143,328 B) | 10,989,664 B (런타임 +3.85MB) | **7,276,704 B (+0.13MB)** |
| 새로 컴파일되는 크레이트 (seccompiler 포함) | 50개 | **1개** (seccompiler. nix는 nok-init가 이미 씀) |
| 같은 크레이트의 다른 판 | rustix 0.38, linux-raw-sys 0.4, thiserror 1 | 없음 |
| 라이선스 | pathrs: MPL-2.0 OR LGPL-3.0-or-later. rust-criu: 라이선스 표기 없음. Zlib 4개 | Apache-2.0 OR BSD-3-Clause |
| `cargo deny check all` | **licenses FAILED** | **모두 통과** |
| unsafe: 우리 코드 | 0 | 2 (`unshare`, `fork`. 스레드 하나인 도우미 안) |
| unsafe: 새 의존성 | 약 2,950 (rustix 0.38 1,477, pathrs 152, libcontainer 61, protobuf 47 등) | 4 (seccompiler) |
| 받아들이는 코드 | libcontainer 25,321줄 + libcgroups 16,481줄 | 런타임 211줄(프로토타입 범위) |
| 컨테이너 안 확인 | pid=1, `CapEff=a80425fb`, `NoNewPrivs=1`, `Seccomp=2`, 막은 시스템 콜 EPERM, `/proc/kmsg` 가림, `/proc/sys`·루트 읽기 전용 | 같음 |
| 컨테이너 stderr | 매번 libcontainer 경고가 섞임(컨테이너 로그가 됨) | 깨끗함 |
| 종료 코드 (nokd가 살아 있을 때) | 7 | 7 |
| 메모리 제한 | SIGKILL, `oom_kill=1` | 같음 |
| 생성→첫 출력 p50 / p99 (30회) | 8.2 / 24.8 ms | **1.4 / 13.4 ms** |
| 스트레스 (할당 스레드 4개) | **멈춤**: 78회 중 58회, 다음 실행은 12회 중 10회 | **200회 중 0회** |
| nokd SIGKILL 뒤 | 컨테이너 생존, 부모는 PID 1 | 같음 |
| 재시작한 nokd의 종료 코드 | 받지 못함(ECHILD) | 같음 |
| musl 정적 빌드 (stable) | 됨. 단 seccomp는 직접 붙여야 함 | 됨 |

두 후보 모두 재시작한 nokd는 종료 코드를 받지 못합니다. 컨테이너가 PID 1로 넘어가고 PID 1이 회수하기 때문입니다. 계획대로 nok-init가 종료 코드를 보관해야 합니다(WBS 2.3, ADR-007).

## 4. A가 멈춘 원인

**관찰**
- 멈춘 자식은 모두 이름이 `tokio-rt-worker`이고 잠든 상태였으며, 부모는 nokd였습니다.
  - 이름이 그대로라는 것은 exec하기 전, 곧 컨테이너 준비 코드 안에서 멈췄다는 뜻입니다.
- 멈춘 자식은 끝나지 않고 쌓였습니다.
- 첫 실행에서는 스트레스 없이, nokd의 네트워크 작업만 돌던 중에 첫 컨테이너부터 멈췄습니다.
- B는 같은 조건에서 한 번도 멈추지 않았습니다.

**코드 근거** (`libcontainer-0.8.0/src/process/fork.rs`)
- libcontainer는 libc의 `fork()` 대신 `SYS_clone3`를 직접 부르고, 자식에서 exec 전에 Rust 코드(메모리 할당, 로그 등)를 돌립니다.
- libc의 `fork()`는 fork 전에 내부 락을 정리해 자식이 안전하게 쓰게 합니다. 직접 부른 clone3는 이 과정을 건너뜁니다.
- 그래서 clone 순간 다른 스레드가 메모리 할당 락을 쥐고 있었다면, 자식이 영원히 기다립니다.
- youki 명령줄 도구는 스레드 하나에서 이 코드를 부르므로 문제가 드러나지 않습니다.

**한계**
- 멈춘 자식의 wchan(커널 안에서 어디서 자는지)은 기록하지 못했습니다. 그래서 "할당 락"은 직접 관찰이 아니라 코드와 패턴으로 추론한 것입니다.

**회피책**
- A를 쓰더라도 B처럼 스레드 하나짜리 도우미 프로세스 안에서 libcontainer를 불러야 합니다. 그러면 "nokd 안에서 함수로 부른다"는 A의 장점이 사라집니다.

## 5. 이 비교의 한계

- 컨테이너 안에서 돈 것은 busybox가 아니라 nokd 바이너리의 시험용 모드입니다.
- seccomp는 RuntimeDefault 전체가 아니라 시험용 필터입니다.
- 컨테이너 네트워크와 이미지 풀은 시험하지 않았습니다.
- 지연은 후보마다 30회 표본입니다. 대략적인 값으로 봐야 합니다.
- B의 코드 줄 수는 프로토타입 범위입니다. Phase 2 전체는 2~3천 줄로 추정합니다.

## 6. 추천

**B(직접 구현)를 추천합니다.**
- A는 nokd 안에서 직접 부르면 멈춥니다.
- A는 `cargo deny`를 통과하지 못하고, 크기·의존성·unsafe 부담이 큽니다.

B의 위험은 보안 검증 부담입니다. 대응은 다음과 같습니다.
- unsafe 2개는 리뷰어 2인이 승인합니다.
- runc와 동작을 대조하는 시험을 둡니다.
- RuntimeDefault seccomp 프로필은 containerd 것을 옮겨 와 시험합니다.
- libcontainer와 runc 구현은 참고 자료로 씁니다.

## 7. 원본

프로토타입 브랜치는 버리는 브랜치이며 main에 머지하지 않습니다.

| 후보 | 브랜치 | 커밋 |
|---|---|---|
| A | `proto/runtime-a` | `28691b8` 공통 시나리오, `cd3e0b6` 런타임, `081a261` 진단, `856e7e2` 스트레스 조기 중단 |
| B | `proto/runtime-b` | `cfd495c` 공통 시나리오, `4761d25` 런타임, `c015c9f` 진단 |

| 서버 실행 | 후보 | 결과 |
|---|---|---|
| [48697007804](https://github.com/NokOS-dev/NokOS/actions/runs/48697007804) | B | 성공 |
| [48693856956](https://github.com/NokOS-dev/NokOS/actions/runs/48693856956) | A | 실패: 첫 컨테이너에서 멈춤 |
| [48697042487](https://github.com/NokOS-dev/NokOS/actions/runs/48697042487) | A | 실패: 스트레스에서 멈춰 시간 초과 |
| [48701628944](https://github.com/NokOS-dev/NokOS/actions/runs/48701628944) | A | 시나리오 끝까지 감. 스트레스는 멈춤 10회 뒤 중단 |

자세한 수치와 로그 요점은 이슈 #52의 댓글 두 개에 있습니다.
