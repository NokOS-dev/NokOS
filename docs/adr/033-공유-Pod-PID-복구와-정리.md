# ADR-033: 공유 Pod PID 1의 nokd 재시작 복구와 정리

- 상태: 제안됨
- 날짜: 2026-12-26
- 결정자: 저장소 관리자 승인 대기

## 배경

[ADR-026](026-Pod-PID-namespace-공유.md)과 [#134의 1차 승인][phase-one]은 내부 pod-init 도우미의 생성·인계·정지·정리를 승인했다. [#152][pr-152]가 main `8573288`에 머지됐다. 운영 바이너리를 쓴 1차 KVM은 인계 중단, 실제 고아 회수, 전용 cgroup과 pin 검사, 정리 재시도를 확인했다. 대역 서비스로 한 #149 재시작 시험도 커널의 namespace 유지와 종료 기록을 확인했다. 실제 nokd가 공유 PID 상태를 복구하고 종료 기록을 소비하는 검증은 2차 항목이다. [1차 KVM 검증][phase-one-kvm]

main `0e7c630`의 시작 순서에는 2차가 다뤄야 할 두 경계가 있다.

1. [nokd 시작][nokd-start]에서 vault HELLO와 일반 컨테이너 감독 복구가 먼저 실행된다. [일반 복구][runtime-recovery]는 컨테이너 상태를 맞춘 직후 `acknowledge`를 호출한다. [현재 ACK 필터][vault-ack]는 일반 컨테이너 상태에서 기다리는 기록만 남기며, `pod-pid.json`의 PID 1은 이 목록에 없다. 해당 종료 기록이 이미 vault에 있다면 `Pods::open` 전에 지워질 수 있다. 운영 중 일반 컨테이너의 `wait_adopted`도 같은 ACK 필터를 호출한다.
2. [CRI 시작][cri-start]은 `Pods::open`, 컨테이너 기록 열기, NRI pending 복구, NRI·스트리밍 및 CRI 서비스 개방 순서다. [Sandbox 열기][pods-open]는 CRI 기록이 없는 디렉터리를 일반 고아로 분류해 제거를 시도한다. [1차 제거 가드][remove-guard]는 같은 잠금 아래 pod-init 기록이나 PID pin이 있으면 이를 거절한다. 이 가드는 자원 보존을 보장하는 경계이며, 종료 기록을 가져오거나 공유 세대를 정리하지 않는다.

## 고려한 선택지

1. **공유 세대만 독립적으로 복구한다.** 1차 저널·소유권 검사를 재사용하고, 기존 vault ACK의 처리 순서와 대상에 공유 세대만 추가한다.
2. **pod-init을 일반 컨테이너로 기록한다.** 일반 감독 코드를 더 많이 재사용할 수 있지만 컨테이너 저장소, cgroup sweep, 상태 공개의 소유권이 함께 달라진다.
3. **운영 복구는 합류와 함께 연결한다.** 같은 시점에 전체 수명주기를 맞출 수 있지만, ACK와 고아 정리 경계를 join·CNI·NRI 변경과 따로 검증하기 어렵다.

## 결정 제안

선택지 1을 제안한다. 범위는 이미 만들어진 내부 공유 PID 세대의 **재발견, 종료 기록 소비, NotReady 전이 및 소유권이 확인된 내부 자원 정리**다. [ADR-026](026-Pod-PID-namespace-공유.md)의 1차 승인, 도우미 인계 절차, v1 저널과 cgroup 초깃값을 유지한다.

### 복구 순서와 종료 기록

1. **첫 일반 ACK 전에 보호 대상을 등록한다.** 같은 부팅의 private Sandbox 디렉터리에서 검증 가능한 전체 세대 ID와 `pod-pid.json`의 호스트 PID·시작 시각 쌍을 찾는다. 일반 복구와 이후 `wait_adopted`의 ACK는 공유 세대가 아직 반영하지 않은 정확한 쌍을 보존한다. 종료 결과 저장에 실패한 경우에도 보호 대상을 유지한다. 기록 스냅샷만 들고 ACK를 먼저 보내는 경우 nokd가 중간에 종료하면 증거가 유실된다. 공유 세대에 해당하지 않는 일반 컨테이너와 고아 기록에는 기존 ACK 계약을 적용한다.
2. **기존 Sandbox 레코드와 대조한 뒤 공개한다.** `Pods::open`의 일반 제거 시도와 NRI pending 복구에 앞서 공유 기록·pin이 있는 디렉터리를 별도 복구 대상으로 분류한다. 분류에는 [1차 가드][remove-guard]를 사용하고 소유권 확인은 내부 도우미의 잠금 및 검증 경계를 따른다. 이미 존재하는 CRI 기록은 NRI·스트리밍·CRI가 그 상태를 읽기 전에 대조한다. CRI 기록이 없는 내부 세대는 내부 복구 대상으로 남긴다.
3. **같은 세대의 결과를 먼저 원자적으로 기록한 뒤 ACK한다.** vault의 `EXITS`에서 같은 PID와 시작 시각을 찾고, 그 쌍을 검증된 세대 저널과 연결한다. 1차 v1 파일의 형식은 유지하고, 2차가 같은 private 디렉터리에 버전 있는 `pod-pid-recovery.json`을 기록하는 방안을 제안한다. 이 기록에는 세대·프로세스 신원, 확인한 종료 결과 또는 미확인 상태, 종료 반영과 정리 진행 여부만 둔다. 종료 사실과 필요한 NotReady 변경이 같은 부팅의 원자 기록에서 복구 가능한 뒤 그 프로세스 쌍만 `ACK_EXITS`로 지운다. ACK 응답 유실이나 재시작에는 저장된 결과로 멱등 재시도한다. [ADR-016](016-nok-init-보관소-프로토콜.md)의 메시지 형식과 FD 키를 재사용한다.
4. **재시작 뒤에도 PID 1의 종료를 감시한다.** 신원이 확인된 pidfd를 감시 대상으로 넘긴다. 실제 nokd 자식일 때만 nokd가 해당 종료 상태를 wait로 소비한다. nok-init의 자식으로 남은 프로세스는 vault의 종료 기록으로 확인한다. pidfd 종료 알림, `ECHILD`, vault 기록 누락은 각각 구분한다. 출처가 확인되지 않는 종료 코드나 OOM 원인은 기록하지 않는다.

### 신원 판정과 안전한 정리

| 복구 관측 | 2차 처리 |
| --- | --- |
| `committed`, 같은 PID 1이 생존 | pidfd를 열고 호스트 PID·시작 시각, 프로세스와 pin의 PID namespace dev/inode, Sandbox 세대와 전용 leaf 및 상위 cgroup 신원을 대조한다. 검증된 동일 프로세스만 내부에서 감시한다. |
| `preparing` 또는 `commit_pending` | 인계 미완료로 분류한다. 살아 있는 PID만으로 커밋을 확정할 수 없다. 진행 중 launcher와의 경쟁을 피하고, 중단된 시도로 확인되고 소유권이 입증된 부분만 기존 Stop/Remove 순서로 되돌린다. |
| 검증된 PID 1 종료 또는 `stopping` | 연결된 CRI 기록이 있으면 NotReady로 기록하고 내부 세대를 사용 불가로 둔다. net·IPC·UTS pin이나 CNI 상태의 생존과는 독립적으로 판정한다. 확인된 소유권 아래 PID pin과 전용 leaf 정리를 이어 간다. |
| 기록 누락·손상, PID 재사용, pin·cgroup 불일치, 최초 identity 저장 전 중단 | 상태를 확인할 수 없는 세대로 보존한다. 접속·합류에 사용할 수 없고, 연결된 CRI 기록은 NotReady로 둔다. 불확실한 소유권으로 신호를 보내거나 unmount·삭제를 하지 않는다. |

자원 변경에는 [1차 Stop/Remove][pod-init-state]의 동일 세대 잠금과 신원 재검사를 사용한다. 소유권을 확인한 PID 1만 pidfd로 종료하고, 전용 leaf에 예상과 다른 task 또는 하위 cgroup이 있으면 보존한다. pin 해제와 leaf 삭제를 확인한 뒤 내부 상태를 정리한다. 중간 실패나 재시작에는 정리 근거를 보존해 같은 세대로 재시도하며, 완료된 정리는 재호출할 수 있다. 정리 중 `pod-pid-recovery.json`만 남는 경우도 일반 Sandbox 고아 정리보다 먼저 분류한다. 복구와 정리에는 상위 Pod cgroup의 `cgroup.kill`을 사용하지 않는다.

NotReady와 정리 완료는 별개 상태다. 현재 [Pods::stop][pods-stop]은 NotReady에서 조기 반환하므로, 2차의 NotReady를 네트워크 정리 완료로 해석하면 CNI DEL이 건너뛰어질 수 있다. 2차는 net·IPC·UTS pin과 CNI DEL에 필요한 기록을 보존하며 기존 일반 Pod의 CNI·NRI 절차를 적용 범위 그대로 둔다. 공유 PID의 Stop/Remove와 CNI·NRI를 연결하는 정책은 3차에서 검토한다.

### 후속 승인 경계

2차는 Ready 전이를 수행하지 않는다. 공유 세대의 건강과 복구 완료는 내부 판단으로만 사용한다. 현재 [Sandbox PID POD 거부][pid-admission]와 [컨테이너 PID POD 거부][pid-join]를 유지한다.

3차는 **2차 복구 검증 뒤 별도 승인**을 받아야 한다. 범위는 동일 세대의 검증된 pin으로 컨테이너가 합류하는 경로, `Create`·`Start`·`Exec`와 `Stop`·`Remove`의 직렬화, CNI·NRI와의 수명주기 및 단독 컨테이너 Stop의 cgroup 경계다. 단독 Stop의 cgroup 종료는 해당 컨테이너에만 적용돼야 하며 같은 Pod의 PID 1과 다른 컨테이너는 살아 있어야 한다. 실제 CRI의 PID POD 수락과 Ready 공개는 합류·종료 검증 뒤 별도 롤아웃 승인 사항이다. #134의 6건과 cri-tools v1.37.0 전체 137건은 그 단계에서 재실측하며 [ADR-022](022-G2-CRI-적합성-범위.md)의 기준 131건을 유지한다.

## 결과와 검증

| 실제 NokOS VM의 2차 KVM 조건 | 합격 기준 |
| --- | --- |
| 검증된 내부 세대가 살아 있는 상태에서 실제 nokd SIGKILL·재시작 | 새 nokd에서 같은 호스트 PID·시작 시각, pidfd 생존, namespace dev/inode·pin·전용 leaf 신원이 일치한다. PID 1 재생성, Ready 전이 및 새 합류가 없다. 별도 세대와 일반 Sandbox가 유지된다. |
| 실제 nokd 부재 중 PID 1 종료 | 같은 PID·시작 시각의 vault 기록을 확인한다. 다른 PID의 기록과 구별하고, 새 nokd의 첫 일반 ACK가 앞서 삭제하지 않는 것을 확인한다. NotReady와 종료 반영의 원자 기록 전후 및 ACK 응답 유실 시점을 각각 검사해 재시작 후 결과가 유지되고 잘못된 중복 소비가 없는지 확인한다. |
| nokd 동작 중 PID 1 비정상 종료 및 시험 전용 leaf의 OOM | pidfd 이벤트, 전용 cgroup의 `memory.events`와 종료 결과를 대조한다. net·IPC pin이 남아 있어도 기존에 연결된 Sandbox 상태는 NotReady이며 해당 세대는 사용 불가다. 같은 ID로 PID 1을 재기동하지 않는다. |
| 부분 인계 및 정리 중단, 확인 불가 상태 | `preparing`·`commit_pending`·`stopping`과 PID 재사용·신원 불일치를 구별한다. 정리 중인 세대만 Stop/Remove를 재시도하고, 소유권이 불명확한 pin과 cgroup을 보존한다. 정상 정리가 완료되면 내부 pin·leaf·복구 기록이 남지 않고 다른 Pod에 영향이 없다. |
| 기존 운영 경로 회귀 | NODE·CONTAINER, 일반 Sandbox 고아 정리·vault ACK 및 일반 CNI·NRI 수명주기가 통과한다. 기존 부팅 사례를 같은 head에서 확인하며 CRI의 PID POD 거부를 유지한다. |

KVM 기록에는 정확한 head, 실제 nokd 재시작 전후 PID, 공유 세대와 PID 1의 신원, 종료 기록 관측·저장·ACK의 순서, 최종 NotReady·자원 상태를 남긴다. 이 단계의 합격은 2차 복구·정리의 검증 결과다.

## 참고

- [#134 1차 승인][phase-one] · [2차·3차 분할 제안][phase-plan] · [#152][pr-152]
- [ADR-006](006-Pod-샌드박스.md) · [ADR-007](007-컨테이너-감독.md) · [ADR-016](016-nok-init-보관소-프로토콜.md) · [ADR-026](026-Pod-PID-namespace-공유.md)

[phase-one]: https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8040932176
[phase-plan]: https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8039984411
[pr-152]: https://github.com/NokOS-dev/NokOS/pull/152
[phase-one-kvm]: https://github.com/NokOS-dev/NokOS/issues/134#issuecomment-8042865732
[nokd-start]: ../../crates/nokd/src/main.rs#L97-L134
[runtime-recovery]: ../../crates/nok-runtime/src/linux/recovery.rs#L55-L90
[vault-ack]: ../../crates/nok-runtime/src/linux/supervise.rs#L134-L172
[cri-start]: ../../crates/nokd/src/main.rs#L486-L540
[pods-open]: ../../crates/nok-cri/src/sandbox/pods.rs#L97-L142
[remove-guard]: ../../crates/nok-runtime/src/linux/sandbox.rs#L155-L179
[pod-init-state]: ../../crates/nok-runtime/src/linux/pod_init/state.rs#L392-L500
[pods-stop]: ../../crates/nok-cri/src/sandbox/pods.rs#L255-L281
[pid-admission]: ../../crates/nok-cri/src/sandbox/convert.rs#L137-L145
[pid-join]: ../../crates/nok-cri/src/containers/convert.rs#L271-L278
