# ADR-027: 비TTY ExecSync 직접 자식의 종료와 회수

- 상태: 1차 운영 구현 범위 승인됨
- 날짜: 2026-12-25
- 결정자: 저장소 관리자 ([작업 대화 승인 기록][implementation-approval])

## 배경

비TTY `ExecSync`에서 nokd가 시작한 helper는 컨테이너의 네임스페이스와 보안 설정을 적용하고 명령을 직접 실행해 wait한다. 요청 시간 제한에 걸리면 현재 nokd는 helper의 프로세스 그룹에 SIGKILL을 보내고 helper를 wait한 뒤 `DeadlineExceeded`를 반환한다. helper가 먼저 죽으면 명령이 nokd에 재부모화될 수 있다. 지금 ExecSync에는 이렇게 넘어온 자식을 식별해 회수하는 전용 경로가 없다. [현재 CRI 종료 경로][exec-sync] · [helper의 직접 자식 wait][helper-wait]

[ADR-023 제안][adr023]은 Start/Stop과 Exec 회수를 함께 검토했다. 승인 범위는 [#148 시험 전용 기술 검증][spike-approval]이었다. #148 `ea217c2`의 runtime VM에서 시험 payload가 자신의 단일 자식을 정상 종료와 시험용 stdin EOF 뒤 각각 직접 wait했다. 또 사전에 pidfd를 확보한 명령이 helper 사망 뒤 시험 subreaper에 재부모화되고, 그 subreaper가 signal 9를 한 번 회수하는 것을 확인했다. 시험용 EOF와 실제 gRPC 취소는 다른 경로다. Exec이 끝난 뒤 수행한 vault 재시작 시험으로 실행 중인 ExecSync의 승계는 검증할 수 없다. runtime VM은 통과했고, 전체 KVM은 별도 AppArmor VM의 콘솔 표식 검사에서 실패했다. [#148][spike] · [원본 콘솔 434–469행, 783–784행, 823행][spike-console]

### 실제 CRI 실패에서 확인한 원인

[#157][diagnostic-pr]의 `3bffa2565a2bbf775d525302b3180699cee2498f` KVM 51765450568에서 `container.go:210`의 `sleep 4321` 요청이 1초에 `DeadlineExceeded`를 받았다. 후속 `pgrep`은 namespace PID 2를 반환했고 해당 Pod 정리도 타임아웃됐다. [결과 원본][diagnostic-artifact]

| 경계 | 같은 컨테이너에서 관측한 값 | 콘솔 행 |
|---|---|---|
| 그룹 SIGKILL 전 | `sleep`은 호스트 PID 2817, namespace PID 2, 시작 tick 10808, 부모 2816이었다. 신호 전에 이 자식의 pidfd를 확보했다. helper 2816이 이끄는 그룹에 SIGKILL이 성공했고 helper는 signal 9로 wait됐다. | 1789–1797 |
| helper wait 직후 및 약 102ms | 같은 PID와 시작 tick의 자식이 `Z`였고 부모는 nokd의 호스트 PID 53으로 바뀌었다. nokd가 동일 pidfd로 실행한 `waitid(WEXITED\|WNOHANG\|WNOWAIT)`는 signal 9를 반환했다. 최초 스냅샷은 helper wait 약 471ns 뒤 시작됐다. | 12, 1798–1805 |
| Pod 정리 및 +10.1초 | 컨테이너 PID 1인 호스트 PID 2815는 SIGKILL 뒤 `zap_pid_ns_processes`에서 대기했고, StopPodSandbox의 종료 확인은 10초에 만료됐다. +10.1초에도 같은 자식은 nokd의 좀비였으며 같은 pidfd의 비소비 wait가 signal 9를 반환했다. | 1790, 1804, 1998–2003 |

시료는 DEBUG 출력 전에 채취됐으므로 순서는 샘플 시각과 `since_wait`로 판단한다. 1929–1930행은 실제 CRI 응답과 StopPodSandbox의 `DeadlineExceeded`를 기록한다. `WNOWAIT`는 회수할 수 있는 종료 상태를 보여 주고 이를 소비하지 않는다. 이 실패에서는 **SIGKILL된 명령이 nokd에 재부모화됐지만 회수되지 않아 PID namespace 종료를 막았다.** 해당 커널 경로는 namespace 외부에 부모를 둔 좀비가 사라지기를 기다린다. 이 실측으로 다른 timeout 실패나 다른 장애 조건의 원인까지 일반화하지 않는다. 전체 critest는 109/137 성공, 14 실패, 14 skip, 0 미실행이었다. [KVM 51765450568][diagnostic-run] · [원본 콘솔과 결과][diagnostic-artifact] · [Linux 6.18.66 PID namespace 종료 코드][kernel-zap]

## 고려한 선택지

| 선택지 | 효과와 비용 |
|---|---|
| **helper가 정상 소유권을 유지하고, 확인된 고아만 인계** | 정상과 취소에서 helper가 직접 자식을 종료·회수한다. helper 사망 경로에만 등록된 pidfd와 재부모화 확인이 필요하다. 제어 fd와 등록 전 장애 경계를 시험해야 한다. |
| **현재의 그룹 SIGKILL에 pidfd 회수만 추가** | 재현된 좀비는 정리할 수 있지만, 매 timeout에서 helper를 먼저 죽일 수 있어 정상적인 취소도 고아 인계 경합에 의존한다. 실제 RPC 취소와 재시작의 소유권은 별도로 해결해야 한다. |
| **nokd에서 범용 wait 또는 숫자 PGID 스캔** | 다른 Exec, 컨테이너 감독, 다른 자식의 wait와 경쟁한다. 숫자 PGID의 재사용이나 그룹 이탈도 구분할 수 없다. #121에서 이 접근을 철회했다. nok-init의 기존 자식 회수는 ADR-007·016을 따른다. [#121][issue121] |
| **Exec 전용 하위 cgroup 또는 Pod별 shim** | 하위 cgroup은 넓은 후손 종료에 쓸 수 있지만 wait 소유권을 주지 않으며 자원 계층과 정리 계약도 바뀐다. Pod별 서비스는 ADR-007의 감독 모델에 상시 프로세스를 추가한다. 두 접근 모두 이번 직접 자식 회수에는 범위가 크다. |

## 결정 제안

첫 구현은 **CRI 비TTY `ExecSync` helper의 직접 자식 한 개(실행 명령)**에 한정한다. CRI 호출 지점이 기존 Exec helper의 이 경로를 명시적으로 선택한다. 비TTY 스트리밍 `Exec`도 같은 helper를 쓰므로 TTY 여부만으로 분기하지 않는다. 기존 helper와 nokd를 재사용한다. 추가 Pod별 서비스, 광범위한 cgroup 기능 변경, 운영 의존성이나 새 `unsafe` 없이 검증하는 것이 제약이다. [ADR-007](007-컨테이너-감독.md) · [ADR-018](018-CRI-스트리밍.md)

### 등록과 wait 소유권

- nokd는 요청과 컨테이너 세대에 연결된 helper와 명령의 신원을 관리한다. 명령은 신뢰된 helper가 제공한 정확한 pidfd와 호스트 PID·시작 tick으로 묶는다. 실제 workload 실행을 허용하기 전에 등록 확인과 취소 전달 경계를 둔다. 생성과 등록 확인 사이에 helper가 죽을 수 있으므로, 해당 구간에서 실행이 해제되지 않고 잔존 자식이 정리되는지 장애를 주입해 입증한다. 안전한 등록 전 정리를 검증하기 전에는 운영 경로를 켜지 않는다.
- helper가 살아 있고 명령의 부모인 동안에는 helper만 명령의 종료 상태를 소비한다. nokd의 요청 작업은 helper만 wait한다. 기존 OCI 제약을 적용한 상태에서 명령 신호 전송과 직접 wait가 가능한지 확인한다. 취소 제어 fd는 workload의 stdin과 분리하고, 명령 exec에 상속되지 않도록 `CLOEXEC` 및 모든 복제본의 수명을 검증한다. 제어 권한을 위해 UID, capability, `no_new_privs`, seccomp, AppArmor 정책을 완화하지 않는다.
- helper가 먼저 끝났다면, 등록한 pidfd와 프로세스 신원이 일치하고 자식이 **실제로 현재 감독자의 자식이 된 경우**에만 인계한다. 필요한 경우 같은 pidfd로 아직 살아 있는 명령에 신호를 보낸다. 이미 종료했다면 해당 상태를 한 번만 소비한다. 부모 확인과 같은 pidfd의 wait 가능 여부를 함께 확인한다. `ECHILD`는 인계 완료나 회수 성공으로 해석하지 않는다.
- 완료, 요청 timeout, RPC 취소, helper 사망이 겹쳐도 각 프로세스의 종료 상태를 소비하는 주체는 한 시점에 하나다. `WNOWAIT` 관측과 실제 소비 wait를 구별한다. 여러 정리 이벤트는 동일 요청의 한 경로로 합치고, 다른 요청이나 컨테이너를 번호만으로 신호 또는 wait하지 않는다. 새 범용 `waitpid(-1)`·`waitid(P_ALL)`이나 PGID 스캔을 nokd에 추가하지 않는다.

### 취소, 무응답, 재시작

| 상황 | 제안 동작과 검증이 필요한 경계 |
|---|---|
| 정상 완료 | helper가 명령을 직접 wait하고 기존 종료 코드를 전달한다. nokd는 helper와 stdout·stderr를 기존 상한 안에서 정리한다. |
| 요청 timeout | 명령이 무응답이면 helper가 정확한 직접 자식을 SIGKILL하고 wait하도록 요청한다. helper가 응답하지 않으면 확인된 helper를 종료하고, 등록된 자식이 실제로 인계된 후에만 위 복구 경로를 쓴다. 유효한 신원이나 부모 확인이 없으면 대상 범위를 넓히지 않고 실패를 드러낸다. |
| gRPC 취소·연결 종료 | gRPC future와 수명이 분리된 요청 작업이 helper, 제어 fd, 파이프를 소유한다. 스폰 전 취소는 명령 시작을 막고, 스폰 후 취소는 정리를 한 번만 요청한다. 클라이언트 연결이 이미 닫혔어도 작업은 제한된 시간 안에 정리를 진행한다. |
| nokd 종료·재시작 | 진행 중이던 ExecSync는 재개하지 않고 취소하는 쪽을 제안한다. 살아 있는 helper는 제어 채널 EOF를 감지해 자식을 종료·회수한다. 이때 실제로 nok-init의 자식이 된 프로세스는 nok-init가 기존 경로에서 회수한다. 재시작한 nokd가 pidfd만으로 nok-init의 자식을 wait할 수는 없다. |
| nokd와 helper의 동시 사망, nokd 부재 중 helper 무응답 | 첫 재시작 시험에서 구별해 기록할 미검증 경로다. 새 nokd가 장애 전 Exec의 식별자, live pidfd 또는 종료 기록을 이어받아야 한다면 ADR-016의 등록·보존·ACK 범위를 별도 승인받는다. 기존 vault를 사용한다는 사실만으로 이 승계를 보장할 수 없다. |

[ADR-016](016-nok-init-보관소-프로토콜.md)

### 기한과 범위

- 양수 ExecSync timeout의 기준 시점과 `DeadlineExceeded` 의미를 유지한다. 등록·제어 대기가 실행 timeout을 리셋하거나 늘리지 않는다. `timeout <= 0`은 실행 제한 없음이며 등록 실패 처리나 취소 정리까지 무한 대기한다는 뜻은 아니다. gRPC deadline은 별도로 지킨다.
- 단조 시계로 등록 기한과 정리 기한을 따로 둔다. 정리 예산은 요청 timeout, gRPC 취소, helper 이상 종료 중 처음 관측한 시점부터 계산한다. 초안의 검증값은 **등록 최대 1초**, **정리 총예산 최대 1초**다. helper 응답 확인, 강제 종료, 재부모화 관측은 하나의 정리 예산을 나눠 쓰며 단계마다 다시 1초를 부여하지 않는다. 값과 분배는 검토·계측 후 승인받는다. 이 예산은 대기 상한으로, 커널이 비정상 상태의 프로세스를 그 안에 종료한다는 보장이 아니다.
- 먼저 회수를 완료할 수 있으면 그 상태를 기록하고 응답한다. 응답 기한을 넘겨야 하는 경우 RPC를 붙잡아 두지 않는다. 정리 기한을 맞추지 못하면 성공으로 기록하지 않고, 여전히 소유한 등록 자식은 정확한 pidfd의 준비 이벤트로 추적한다. 추적 한도를 넘으면 새 실행 등록을 제한한다. 고아를 계속 폴링하는 무한 작업이나 timeout 후 종료 상태를 소비하지 않고 버리는 처리는 피한다.
- 첫 구현이 보장하려는 단위는 직접 자식 1개다. 손자·데몬화·프로세스 그룹 이탈에 대한 회수 보장, TTY·스트리밍 Exec, Start/Stop의 신호·grace, Pod PID 1 또는 cgroup 모델, 보관소 프로토콜 확대는 범위 밖이다. 기존 환경에서 해당 경로를 회귀 시험한다.

## 결과 및 검증

운영 적용의 승인 기준은 **실제 CRI 호출에서 신호 전송, 동일 자식 종료, 소비 wait 한 번, Pod 정리 완료**를 함께 확인하는 것이다. `cgroup.procs`의 빈자리, `WNOWAIT` 또는 `ECHILD` 하나만으로 합격 처리하지 않는다. 회수 성공과 실패를 구별할 수 있도록 시험에서는 요청 ID·호스트 PID·시작 tick·PPid·상태·signal·단조 시각을 남긴다. 명령줄·환경 변수·자격 증명은 새 운영 로그에 기록하지 않는다.

| 검증 | 합격 기준 |
|---|---|
| 정상 및 명령 무응답 | 실제 비TTY CRI에서 정상·명령 없음·실행 오류의 종료 코드와 출력 제한을 확인한다. 무응답에서는 1초 timeout이 `DeadlineExceeded`를 반환하고, helper가 살아 있는 채 자식을 종료·회수한다. 후속 부재 확인과 StopPodSandbox가 성공한다. |
| 장애 주입 | pidfd 확보·등록 확인 전후, helper SIGKILL 및 OOM, 제어 fd 닫힘·무응답을 각각 주입한다. 실제 재부모화와 정확한 pidfd의 wait를 확인하고, 회수된 자식의 신원과 기록이 일치해야 한다. 등록 실패 경로에서 workload 또는 자식이 남지 않아야 한다. |
| gRPC 취소와 동시 실행 | 실제 gRPC 연결을 스폰 직전·등록 중·실행 중·출력 drain 중에 끊고 timeout과 동시에 취소한다. 동일 Pod의 다른 Exec 및 병행 Stop/Remove를 섞어 다른 요청의 신호·wait를 가로채지 않는지 확인한다. PID 재사용, 중복 인계·소비 경쟁 및 출력 fd 누수를 점검한다. |
| nokd 재시작 | 살아 있는 helper가 EOF로 자식을 종료·회수하는지부터 확인한다. helper 사망·재부모화 경계에서 nokd도 종료한 사례를 따로 실행한다. 누가 각 프로세스를 실제로 종료·회수했는지, 컨테이너와 로그 복구가 유지됐는지 기록한다. 검증하지 못한 경로는 범위와 잔여 위험을 승인자에게 남긴다. |
| 전체 KVM | 동일 head에서 기존 runtime VM, crictl 스트리밍, AppArmor·NRI, 클러스터 smoke와 정리 및 고정 cri-tools v1.37.0 Full critest를 실행한다. 137개 기준과 131개 통과 gate로 판정하고 inventory 이름 대조, 성공·실패·skip·미실행 수를 남긴다. 환경·콘솔 수집 오류와 실제 CRI 실패를 구분하고, 대상 시험 및 관련 Stop 회귀를 반복 확인한다. [ADR-022](022-G2-CRI-적합성-범위.md) |

제한된 #148 spike와 #157 진단은 위 운영 설계를 검증하는 입력이다. 저장소 관리자가 위 1차 구현 범위를 승인했으며, 운영 구현과 검증은 별도 PR에서 진행한다.

## 참고

- [이슈 #135][issue135] · [이슈 #121][issue121] · [ADR-023 선행 제안][adr023]
- [ADR-007](007-컨테이너-감독.md) · [ADR-016](016-nok-init-보관소-프로토콜.md) · [ADR-018](018-CRI-스트리밍.md)
- [#148 기술 검증][spike] · [#157 진단 PR][diagnostic-pr] · [#157 재현 KVM][diagnostic-run]

[issue135]: https://github.com/NokOS-dev/NokOS/issues/135
[issue121]: https://github.com/NokOS-dev/NokOS/issues/121
[adr023]: https://github.com/NokOS-dev/NokOS/blob/4de4b3860b861d59b44c7ac4663bfadeef6cb427/docs/adr/023-CRI-%EC%8B%9C%EC%9E%91%EA%B3%BC-Exec-%ED%9A%8C%EC%88%98.md
[implementation-approval]: https://github.com/NokOS-dev/NokOS/issues/135#issuecomment-8067294790
[spike-approval]: https://github.com/NokOS-dev/NokOS/issues/135#issuecomment-8031477303
[spike]: https://github.com/NokOS-dev/NokOS/pull/148
[spike-console]: https://github.com/NokOS-dev/NokOS/actions/runs/51582030791/artifacts/17769889175
[diagnostic-pr]: https://github.com/NokOS-dev/NokOS/pull/157
[diagnostic-run]: https://github.com/NokOS-dev/NokOS/actions/runs/51765450568
[diagnostic-artifact]: https://github.com/NokOS-dev/NokOS/actions/runs/51765450568/artifacts/17842367359
[kernel-zap]: https://github.com/gregkh/linux/blob/v6.18.66/kernel/pid_namespace.c#L248-L275
[exec-sync]: https://github.com/NokOS-dev/NokOS/blob/0e7c63038edcb8b057c4062be2f90360f7aa6037/crates/nok-cri/src/streaming/exec.rs#L317-L361
[helper-wait]: https://github.com/NokOS-dev/NokOS/blob/0e7c63038edcb8b057c4062be2f90360f7aa6037/crates/nok-runtime/src/linux/exec.rs#L173-L193
