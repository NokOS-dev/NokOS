# ADR-023: CRI 시작 확인과 Exec 종료·회수

- 상태: 제안됨
- 날짜: 2026-12-24
- 결정자: 저장소 관리자 승인 대기

## 배경

WBS 3.8·3.11에서 StartContainer는 준비된 init의 시작 FIFO를 열고 running 상태를 기록한다. ADR-004에 따라 init은 시작 신호를 받은 뒤 capability, no_new_privs, seccomp를 적용하고 workload로 exec한다. 응답에는 workload의 exec나 SIGTERM 핸들러 설치를 확인하는 절차가 없다. StopContainer는 선택된 stop signal을 보낸 뒤 CRI 요청의 grace를 기다리고 필요하면 SIGKILL한다. RPC 취소 이후에도 기존 종료 작업은 완료한다.

Exec 도우미는 호출자 또는 자신이 만든 프로세스 그룹에서 명령을 실행하고 결과를 기다린다. 타임아웃이나 스트림 단절 때 현재 경로는 그룹에 SIGKILL을 보내고 도우미를 wait한다. ADR-007·016에 따라 nokd의 subreaper는 컨테이너 init을 감독하고, 재시작 사이의 종료 코드와 fd는 nok-init이 맡는다. Exec으로 생긴 하위 프로세스에는 이 경로의 전용 등록이나 대기 소유자가 없다.

### 실제 NokOS KVM 재현

조사 head `1de47b6`의 전체 critest에서 idempotence의 첫 Stop과 기본 stopping container 모두 실패했다. 두 컨테이너는 Start 완료 로그에서 약 1.3ms 또는 0.5ms 뒤에 SIGTERM을 보낼 시점에서 PID namespace의 PID 1이었다. 당시 `Name=exe`, `SigCgt=0x440`였으며 TERM 비트 `0x4000`은 없었다. 첫 사례는 같은 호스트 PID 1591과 시작 ticks 4966에서 grace 종료 무렵 `Name=top`, `SigCgt=0x3807a27`로 관측됐다. 요청이 60초에 취소된 뒤 SIGKILL로 종료됐다. 이는 exec 및 TERM 핸들러 설치 전 첫 신호의 경합을 뒷받침한다. 핸들러가 없는 PID namespace init의 기본 TERM 처리와 외부 SIGKILL의 차이는 커널 문서와 일치한다. [계측 콘솔 783–917행](https://github.com/NokOS-dev/NokOS/actions/runs/51507896876/artifacts/17737957566), [pid_namespaces(7)](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)

그 첫 사례에서 60초 유예에 98.429ms의 상태 확인 초과 대기가 있었다. 현 구현의 100ms 폴링 간격이 남은 시간보다 길어질 수 있기 때문이다. 폴링 수정을 하더라도 60초 grace를 모두 쓰는 상황에선 같은 60초 상한의 업스트림 요청이 SIGKILL 및 상태 확인보다 먼저 끝날 수 있다.

같은 KVM에서 ExecSync의 도우미 2022는 그룹 SIGKILL 후 signal 9로 회수됐다. 후속 CRI ExecSync에서 `pgrep sleep`이 namespace PID 2를 반환했다. StopPodSandbox가 컨테이너 init 2021에 SIGKILL한 뒤 10초가 지나도 init은 `State=I`, `wchan=zap_pid_ns_processes`에 있었다. 첫 계측의 부모별 자식 인터페이스는 PID 2의 호스트 PID를 제공하지 않아, cgroup 멤버와 시작 ticks를 신호 전후에 비교하는 재검증을 추가했다. Linux 6.18.66의 이 종료 경로는 namespace 외부의 부모를 둔 좀비가 회수되기를 기다린다. [계측 콘솔 949–1068행](https://github.com/NokOS-dev/NokOS/actions/runs/51507896876/artifacts/17737957566), [Linux v6.18.66 pid_namespace.c](https://github.com/gregkh/linux/blob/v6.18.66/kernel/pid_namespace.c#L248-L275)

같은 실행의 runtime VM 시험은 신호 이전에 고정한 pidfd로 SIGKILL된 명령을 직접 wait하고 컨테이너 종료를 검증했다. 실제 nokd에서 이 소유권을 부여하려면 동시 Exec과 재시작/OOM 경계를 포함한 설계 결정이 필요하다. [runtime VM 콘솔](https://github.com/NokOS-dev/NokOS/actions/runs/51507896876/artifacts/17738110591)

### 폴링 수정 후 관측

`f4008bb`는 다음 상태 확인을 남은 grace 또는 기존 폴링 간격 중 짧은 시간까지만 예약한다. 조사 head `b77e48f`에서 idempotence의 첫 Stop은 여전히 exec 전 PID 1의 핸들러가 없는 상태에 걸렸다. 60초 유예 대기의 실측은 처음 조사에서 60.098429초, 수정 뒤 60.001006초였다. client의 60초 만료와 그 뒤 SIGKILL은 남았다.

같은 재검증의 ExecSync는 그룹 신호 직전 `sleep` 호스트 PID 838, namespace PID 2, 시작 ticks 2004, 부모 837을 포착했다. 도우미 837을 signal 9로 wait한 뒤 두 PID가 procfs에서 사라졌고 시험은 통과했다. 조사는 기존 종료 및 회수 구현을 그대로 썼으므로 첫 조사에서 관측한 회수 문제가 해소됐다는 근거는 없다. [재검증 계측 콘솔](https://github.com/NokOS-dev/NokOS/actions/runs/51513079967/artifacts/17740163032)

같은 head의 별도 KVM 반복에서도 호스트 PID 1168, namespace PID 2, 부모 1167을 신호 전에 확인했다. 그룹 SIGKILL 및 도우미 wait 직후 도우미와 명령 모두 procfs에서 사라졌고 ExecSync는 통과했다. 첫 조사에서는 실제 CRI 실패와 init의 namespace 종료 대기를 확인했으나, 두 후속 시험에서 실패가 재현되지 않아 실패한 CRI 요청의 자식 Z 상태와 재부모화 대상은 직접 관측하지 못했다. 기존 runtime VM의 특정 pidfd 회수와 커널의 대기 경로를 설계 검증의 기준으로 삼는다.

반복의 기본 Stop은 Start 완료 로그 약 0.5ms 뒤 SIGTERM 직전에 TERM 핸들러가 없는 PID 1에서 실패했고, grace 경과는 60.001055초였다. removing stopped container의 첫 Stop도 동일한 초기 상태로 실패했다. 이 사례에서는 실측 대기 60.065589초가 남았다. 수정은 예약하는 폴링 지연을 제한하며 실행 시점의 최대 지연을 보장하지 않는다. [동일 head 반복 계측](https://github.com/NokOS-dev/NokOS/actions/runs/51517927604/artifacts/17740304587)

## 고려한 선택지

### Start/Stop

1. **현 grace와 PID 1 신호 의미 유지.** 관측된 초과 대기가 있으면 기존 계약 안에서 바로잡는다. PID 1의 핸들러가 없는 동안의 SIGTERM 전달과 workload 초기화 완료는 런타임이 보장할 수 없다. 요청 grace와 같은 상한을 쓰는 업스트림 시험은 강제 종료가 필요한 경우 응답까지 기다릴 여유가 없다. 향후 업스트림에 종료 관찰 여유를 제안할 수 있으며 현 v1.37.0, 분모와 gate는 유지한다.
2. **실제 exec 확인을 StartContainer 계약에 추가.** 기존 ready/FIFO 뒤에 오류 전달 및 close-on-exec 확인을 도입한다. exec 성공, exec 직후 정상 종료, exec 전 실패, helper 사망 및 동시 Stop/Remove를 구분한다. 상태 공개 시점, fd 폐기 및 nokd 재시작 계약을 정의해야 한다. 이 확인으로 workload의 SIGTERM 핸들러 등록까지 보장할 수 없다.
3. **런타임 관리 PID 1 또는 신호 중계 도입.** 신호를 대기열에 두고 workload와 수명을 분리할 수 있으나 PID 1, 신호 의미, 종료 코드 및 회수 소유권이 컨테이너 전반에서 달라진다. 별도 프로세스와 격리 검토가 필요하다.

### ExecSync 및 스트리밍 Exec

1. **도우미가 자신이 시작한 명령의 종료와 wait를 완료한다.** 시간 제한·클라이언트 단절에서 제어 통로로 도우미에게 종료를 요청한다. 도우미는 명령 그룹의 신호와 wait를 확인한 후 결과를 반환하고, 자신은 직접 SIGKILL 대상에서 분리한다. TTY의 세션과 전경 그룹, Ctrl-C/resize, stdout/stderr 파이프 종료와 병행 Exec의 경계를 보장한다. 제어 fd의 권한과 CLOEXEC, 도우미가 workload의 seccomp·자격을 적용하는 현재 순서를 고려해 감독 주체의 위치를 spike에서 검증한다. workload 프로필을 완화하는 방식은 피한다. 도우미가 OOM 또는 SIGKILL로 먼저 죽을 때에는 대상 PID와 수명 등록을 이용하는 제한된 복구 경로가 필요하다.
2. **정확한 pidfd의 등록과 감독자 소유 회수를 설계한다.** 도우미가 살아 있을 때 식별된 프로세스의 pidfd를 Exec 요청에 등록하고, 도우미가 죽어 자식이 실제로 감독자에 재부모화된 뒤 그 pidfd로 회수한다. 정상 wait와 취소 wait의 단일 소유자, 동시 요청, 후손이 그룹을 떠난 경우, OOM·nokd 죽음 및 ADR-016 보관소의 연동을 설계한다. 기존 VM의 단일 command 예제는 검증의 기준이다. #121에서 기각된 숫자 PGID 스캔은 다른 요청에 영향을 줄 수 있다.
3. **Exec 전용 하위 cgroup을 추가한다.** 전체 후손에 SIGKILL을 보내는 범위를 제한할 수 있다. cgroup.kill 자체는 종료 코드 회수나 좀비의 부모 소유권을 해결하지 않는다. cgroup 계층, 노드 통계, Pod 제한과 삭제 복구에도 영향이 있어 1 또는 2와 별도로 비교한다.

## 결정 제안

Start/Stop은 선택지 1의 현 계약을 유지한다. Start 응답에 exec 확인이 필요한 근거가 확보된 경우 선택지 2를 별도로 결정한다. Exec은 선택지 1의 도우미 소유 정상 회수와 선택지 2의 제한된 사망 복구를 검증할 spike의 승인을 요청한다. 구현 전 정상·취소·사망 요청별 소유권과 동시성, 제어 fd 수명, 기존 nokd/보관소 프로토콜 변경 여부를 확정한다. 신규 의존성이나 unsafe가 필요해지면 이유와 위치를 별도로 승인받는다.

## 검증 범위 및 영향

- Start 직후 Stop, TERM 처리 및 미처리 PID 1, 사용자 지정 stop signal, timeout=0 및 유예 경계, 요청 취소·병행 Stop/Remove·nokd 재시작을 확인한다. SIGKILL이 요청 grace 전에 전송되지 않아야 한다.
- 정상 Exec, 타임아웃, 클라이언트 취소, TTY/pipe, 병행 Exec, 그룹 이탈과 자손, helper OOM/강제 종료 및 nokd 재시작을 확인한다. 같은 PID나 PGID 재사용 시 다른 요청을 종료하거나 회수하지 않아야 하며, PID namespace 종료와 cgroup 삭제를 지연시키는 좀비가 없어야 한다.
- 기존 runtime VM의 pidfd 회수 사례, crictl 스트리밍, 클러스터 smoke, v1.37.0 전체 critest를 실행한다. 환경 실패와 CRI 실패, 성공·실패·skip·미실행, 137개 분모 및 95% gate를 기록한다.
- 운영 이미지에 신규 도구나 서비스 없이 검증하고 운영 로그와 시험 계측에서는 명령줄·환경 변수 및 자격 증명을 수집하지 않는다.

## 참고

- [ADR-004](004-OCI-런타임-구현.md), [ADR-007](007-컨테이너-감독.md), [ADR-016](016-nok-init-보관소-프로토콜.md), [ADR-018](018-CRI-스트리밍.md)
- [#121](https://github.com/NokOS-dev/NokOS/issues/121), [#135](https://github.com/NokOS-dev/NokOS/issues/135)
- [#133 기준 실측](https://github.com/NokOS-dev/NokOS/actions/runs/51492682482/artifacts/17731467940)
