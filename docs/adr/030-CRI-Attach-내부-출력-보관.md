# ADR-030: 로그 경로가 없는 CRI Attach의 출력 보관

- 상태: 제안됨
- 날짜: 2026-12-26
- 결정자: 저장소 관리자 승인 대기

## 배경

cri-tools v1.37.0의 `Streaming runtime should support attach [Conformance]`는 로그 경로 없이 만든 컨테이너에 연결하고, stdin으로 보낸 명령의 응답을 stdout에서 받는다. [#133 통합 실측][g2-record]에서 URL 발급과 스트림 연결 뒤 stdout이 비어 60초에 실패했다. [원본 콘솔][g2-artifact] 854–883행과 [업스트림 검사][upstream-attach]가 이 결과를 보여 준다. 업스트림의 [Pod 설정][upstream-pod]은 `log_directory`를 생략한다.

main `0e7c630`의 처리 순서는 다음과 같다.

1. [경로 변환][convert]은 Sandbox의 `log_directory`와 컨테이너의 `log_path` 중 하나라도 비면 `None`을 반환한다. [컨테이너 생성][create]은 빈 경로를 CRI 기록에 남기고 `None`을 백엔드에 넘긴다.
2. [백엔드 생성][backend]은 경로가 주어진 경우에만 stdout·stderr 파이프와 파일 복사를 붙인다. stdin 파이프는 요청에 따라 별도로 붙으므로 로그가 없어도 Attach 입력은 전달할 수 있다.
3. [Attach 대상 선택][target]은 CRI 기록의 경로를 사용한다. [Attach 처리][attach]는 경로가 있을 때 파일 끝부터 `Follow`하고 시작점을 확보한 뒤 입력을 넘긴다. 경로가 비면 출력 작업이 생성되지 않는다. [기존 crictl Attach 시험][crictl]은 `reader.log`를 지정하므로 이 차이를 검사하지 않는다.

[ADR-018](018-CRI-스트리밍.md)은 연결 방식, 토큰과 스트림 프로토콜을 정한다. 로그 경로가 없는 컨테이너의 출력 보관 정책은 정하지 않는다. 기존 CRI 파일은 kubelet이 회전하고 [디버그 파일][debug-path]은 nokd가 회전한다. [재시작 경로][recovery]도 현재 이 구분으로 writer를 복구한다. 새 저장 경로를 지정하는 변경에는 회전, 용량 및 삭제 책임도 따른다.

## 고려한 선택지

1. **경로가 모두 생략된 컨테이너에 런타임 소유 파일을 할당.** 기존 파이프, CRI 인코더, 회전 writer, `Follow`, nok-init 보관소를 재사용한다. 별도 보관·정리 정책과 회전 소유권을 정해야 한다.
2. **크기가 제한된 메모리 버퍼와 다중 구독.** 디스크 쓰기를 피할 수 있다. 구독자의 속도와 출력 유실을 제어할 새 전달 경로가 필요하고, nokd 재시작 시 버퍼가 사라진다.
3. **로그 경로를 지정한 요청만 출력 Attach를 지원.** 기존 저장 계약을 유지한다. #136의 업스트림 1건은 실패로 남는다.

## 결정 제안

선택지 1을 제안한다. 처음에는 두 경로 필드를 모두 생략한 경우에만 적용한다. 부분 지정 요청은 기존 동작을 유지하고, 두 필드를 지정한 요청은 현재의 경로 검증과 kubelet 회전 및 `ReopenContainerLog`를 사용한다. Attach URL, SPDY와 `stdin_once`는 기존 계약을 따른다.

| 항목 | 승인 요청 |
| --- | --- |
| 위치와 소유권 | 기존 STATE 아래 `/var/lib/nok/attach-logs/<container-id>/0.log`를 사용한다. 런타임이 생성한 전체 ID로 경로를 결정하고, 내부 루트와 컨테이너 디렉터리는 런타임만 관리한다. STATE가 없는 부팅에서는 기존 `/var` 인메모리 정책을 따른다. |
| 보관과 읽기 | Create 단계에서 writer와 출력 파이프를 준비하고 실제 경로를 런타임 상태에 기록한다. Attach는 연결 시점 이후 출력을 기존 `Follow`로 읽고 stdin과 tty의 현재 동작을 유지한다. 느린 구독자가 writer를 막지 않으며, 읽기 전에 회전으로 사라진 출력은 복구 범위에서 제외한다. |
| 용량 | 기존 크기 회전을 재사용한다. 검토용 초깃값은 파일당 2 MiB, 활성 파일 포함 2개, 노드 전체 파일 데이터 예약 256 MiB이며 메모리 기반 `/var`에는 더 낮은 예산을 적용한다. 정확한 메모리 예산과 파일시스템 여유분을 승인 전에 결정한다. 새 컨테이너에 예약할 수 없으면 `CreateContainer`가 `ResourceExhausted`를 반환한다. 이미 실행 중인 컨테이너의 로그 쓰기 실패는 기존 복사기의 읽기 지속과 유실 기록 방식을 따른다. |
| CRI 계약 | 실제 내부 경로와 kubelet이 전달한 `ContainerStatus.log_path`를 구분한다. 생략된 요청의 status 경로는 빈 값으로 유지한다. 내부 회전은 nokd가 맡으며, 내부 파일에 대한 `ReopenContainerLog`는 기존의 경로 미지정 요청과 같은 `FailedPrecondition`을 반환한다. stdin-only Attach는 현재 계약을 유지한다. |

### 수명과 실패 처리

- **생성 및 rollback.** 동일 컨테이너 세대에 대해 용량을 예약하고, 내부 writer·파이프 준비와 상태 기록을 완료한 뒤 기존 CRI/NRI 공개 경계를 통과시킨다. 준비나 커밋에 실패하면 이번 시도가 만든 내부 파일과 보관된 FD를 정리하고, 정리가 끝난 뒤 예약을 돌려준다. kubelet이 지정한 파일에는 기존 rollback 계약을 적용한다.
- **종료 및 삭제.** Stop은 기존처럼 컨테이너를 종료하며, 내부 출력은 Remove까지 보관한다. Remove는 새 Attach를 막고 기존 writer·reader의 종료를 확인한 후 내부 디렉터리와 예약을 정리한다. 완료된 Remove의 재호출은 성공한다. 삭제 중 실패하거나 열려 있는 파일이 남아 있으면 그 용량을 계속 계산하고 이후 정리를 재시도한다.
- **nokd 재시작과 노드 재부팅.** 재시작 시 컨테이너 상태의 실제 로그 경로와 기존 vault 파이프로 writer를 복구한다. 내부 파일의 회전 및 소유권을 같은 정책으로 복원하고, 기존 CRI 기록의 외부 경로 의미를 보존한다. 현재 복구에 쓰는 `cri` 구분만으로는 회전 소유자를 알 수 없으므로 파일의 소유 구분을 복구 시에도 확정할 수 있어야 한다. 복구 가능한 컨테이너와 진행 중 생성 기록을 먼저 대조한 뒤, 소유자 없는 내부 디렉터리만 정리한다. 재부팅을 가로지르는 출력 보존은 제공하지 않는다.
- **기존 컨테이너.** 이미 실행 중인 경로 미지정 컨테이너는 생성 시 출력 파이프를 받지 않았다. 새 계약은 재생성 후 적용한다. Attach 연결 도중 기존 컨테이너의 출력 fd를 교체하는 기능은 범위 밖이다.

## 결과와 검증

- 승인 후 로그 경로가 없는 컨테이너를 실제 CRI로 만들고, Attach 연결 뒤 생성된 stdout·stderr를 수신한다. 로그 경로 지정, stdin-only, non-TTY와 기존 TTY 매핑, 회전 중 읽기, 복수 연결, nokd 재시작을 기능 시험으로 확인한다.
- **출력 폭주와 용량 상한.** 한 컨테이너와 여러 컨테이너에서 각각 보관량을 넘는 출력을 연속으로 만들고, 회전 중 파일별·컨테이너별 상한과 노드 전체 예약 한도를 확인한다. 느린 Attach 연결이 있어도 컨테이너의 출력 처리는 진행된다. 새 예약 한도를 넘으면 생성이 `ResourceExhausted`로 종료되고 내부 파일·예약을 남기지 않는다.
- **재시작 복구.** 출력과 회전이 진행 중인 컨테이너를 유지한 채 nokd를 재시작한다. 같은 컨테이너의 내부 경로에서 writer 하나만 복구되고, 새 Attach에서 재시작 이후 출력이 전달되는지 확인한다. 새 요청을 받기 전에 회전 소유권과 남은 예약을 복원해 합산 상한을 유지한다.
- **실패와 삭제.** 생성 실패의 rollback, Stop 후 Remove, 반복 Remove 및 Attach가 열린 상태의 Remove를 확인한다. 제거가 끝나면 해당 컨테이너의 내부 파일·열린 FD·예약이 모두 사라지고 다른 컨테이너의 파일은 유지된다. 정리가 지연되거나 재시도가 필요할 때는 남아 있는 파일과 열린 FD의 용량을 계속 계산한다.
- 기존 `crictl attach`, `exec`, `cri-stats`의 로그 재열기 및 nokd 재시작 시험도 통과시킨다.
- 동일 head의 고정 cri-tools v1.37.0 Full critest에서 해당 Attach 1건의 전이를 확인한다. 기존 137개 인벤토리와 성공·실패·skip·미실행을 함께 대조한다. G2 기준은 [ADR-022](022-G2-CRI-적합성-범위.md)의 131/137이다.

## 참고

- [#136 요구 사항과 선행 제안][issue]
- [ADR-016](016-nok-init-보관소-프로토콜.md), [ADR-018](018-CRI-스트리밍.md), [ADR-020](020-쓰기-가능한-호스트-경로.md), [계획서 5.4와 5.6](../plan.md)

[issue]: https://github.com/NokOS-dev/NokOS/issues/136#issuecomment-8017333857
[g2-record]: https://github.com/NokOS-dev/NokOS/issues/132#issuecomment-8060974952
[g2-artifact]: https://github.com/NokOS-dev/NokOS/actions/runs/51747046739/artifacts/17836855795
[upstream-attach]: https://github.com/kubernetes-sigs/cri-tools/blob/v1.37.0/pkg/validate/streaming.go#L291-L344
[convert]: ../../crates/nok-cri/src/containers/convert.rs#L373-L388
[create]: ../../crates/nok-cri/src/containers/store.rs#L356-L376
[backend]: ../../crates/nokd/src/containers/cri.rs#L183-L225
[target]: ../../crates/nok-cri/src/streaming/server.rs#L275-L296
[attach]: ../../crates/nok-cri/src/streaming/attach.rs#L49-L124
[crictl]: ../../xtask/src/test_cri_streaming.rs#L110-L114
[debug-path]: ../../crates/nok-runtime/src/log/mod.rs#L41-L48
[recovery]: ../../crates/nokd/src/supervision.rs#L136-L193
[upstream-pod]: https://github.com/kubernetes-sigs/cri-tools/blob/v1.37.0/pkg/framework/util.go#L255-L269
