# WBS 3.14 CRI 전체 호환성 시험 보고서

- 실측일 2026-12-23
- 관련 이슈 #132, #94 결정 7, PR #133
- G2 기준은 업스트림 검증 항목 95% 이상 통과 및 나머지 사유 기록이다.

## 1. 시험 조건과 재현

| 항목 | 값 |
|---|---|
| 바이너리 | cri-tools v1.37.0 linux/amd64 공식 릴리스 (`13496db06e3f6636a0855977dd86344698dfc501` 태그 커밋) |
| 공식 tarball SHA-256 | `e39780b83deac72e3d70599a6641f4db7661b63ebe15aa6d9f6d46dde06a4c05` |
| 병렬 실행 | vendored Ginkgo v2.32.1, Go 1.26.11 정적 빌드, 프로세스 2개. 첫 실측 CLI SHA-256 `1c0afcf9e2ca50dcd4f36f3b26f3fc79c3836ef0d590835844d82e7bae032263` |
| 러너·VM | nokos-ci, QEMU/KVM, x86_64, 2 vCPU, 3 GiB RAM, 새 4 GiB STATE 디스크(파티션 4094 MiB). 클러스터 없는 VM 한 대 |
| OS | Linux 6.18.66, 실제 nok-init PID 1·nokd, CNI v1.10.0 bridge·host-local·portmap(nftables), 시험 initramfs를 tmpfs 루트로 전환 |
| 설정과 도구 | NOKCONFIG 설정 드라이브와 NOKTEST 시험 드라이브 분리, `nok.test=critest`로 실행, 실제 `/run/nok/cri.sock` 두 서비스 사용. 시험용 nft·ipcmk·sleep은 운영 rootfs에서 제외 |
| 이미지 | `registry.k8s.io`, `gcr.io/k8s-staging-cri-tools`의 21개 참조(일부 같은 콘텐츠의 태그 별칭). `k8s.gcr.io/pause:3.9` 같은 이미지 미러. 인덱스/매니페스트 및 모든 blob SHA-256 검증. 참조 목록과 핀은 `xtask/src/test_critest/images.rs` |
| 네트워크 | VM 자체 고정 IPv4 10.0.2.15/24, 기본 게이트웨이 없음, DNS 루프백, QEMU IPv6 외부 연결 비활성화. 러너의 읽기 전용 레지스트리와 시험 SNTP만 이용 |

승인된 브랜치에서 다음 명령으로 기존 VM 사례와 클러스터 smoke를 포함하여 순차 검증한다. `cluster=false`를 지정하면 클러스터 smoke 없이 같은 전체 critest를 실행할 수 있다.

```sh
gh workflow run kvm.yml --ref <branch> -f critest=true -f cluster=true
gh run watch <run-id>
gh run download <run-id> --name critest-results
```

직접 실행 명령은 러너에서 `cargo xtask test critest`이다. 개발 문서의 [CRI 전체 호환성 시험](development.md#cri-전체-호환성-시험-wbs-314), [러너 보안 4.5절](ci-runner-security.md#45-cri-전체-호환성-시험-wbs-314-132)을 따른다. 전체 검증 결과와 캡처한 원문은 각 Actions 실행의 `critest-results` artifact에 있다. 커밋에 VM 디스크나 외부 바이너리는 넣지 않는다.

## 2. 첫 실측 (`ed58f65`)

실측 이전 `38caf6b`의 KVM [51245212843](https://github.com/NokOS-dev/NokOS/actions/runs/51245212843)은 설정·시험 FAT 마운트 충돌 가능성의 교정 때문에 클러스터 시작 전 기존 VM 시험 단계에서 취소했다. 대기 중이던 `2925b0c`의 [51246795177](https://github.com/NokOS-dev/NokOS/actions/runs/51246795177)은 교정된 head 실행으로 대체했다. 두 실행 모두 실제 critest에는 도달하지 않았다.

- [일반 CI 51248510673](https://github.com/NokOS-dev/NokOS/actions/runs/51248510673) 7개 검사 성공.
- [KVM 51248514964](https://github.com/NokOS-dev/NokOS/actions/runs/51248514964) 빌더 시험 및 crictl, 기존 VM 부팅 27개, 클러스터 합류·상태·smoke·정리 모두 성공. critest만 G2 목표 미달로 실패를 반환했다. 운영 디스크 `nokos.img`의 SHA-256은 `e7f60c056b4a89d583bbed2fc99aabfc3c5f83869d62e314c9ba4bb1874b5b15`이며 운영 rootfs manifest에 시험 도구나 쉘·SSH가 없음을 확인했다.
- VM 시험 시간 210.1초, Ginkgo 검증 205.363초. `critest-test: complete exit=1`까지 확인했고 suite-level failure가 없었다. 설정 로드, STATE 마운트, 시간 동기화, 실제 CRI 소켓 연결을 확인했다. 이미지 21개 참조를 러너에서 검증했다. Ginkgo random seed `1798013288`, parallel total 2, focus/label filter 없음, fail-fast 꺼짐. `benchmark` skip은 critest가 기본 검증 모드에서 설정한 문자열이다.

| 항목 | 수 |
|---|---:|
| 등록된 Linux 시험 전체 | 142 |
| 업스트림 기본 검증에서 제외된 벤치마크 | 5 |
| G2 검증 분모 | 137 |
| 성공 | 82 |
| 실패 | 19 |
| 명시적 skip | 36 |
| 미실행 | 0 |
| 통과율 (성공/검증 전체) | **59.85%** (82/137) |
| 참고 (성공/실행 성공·실패) | 81.19% (82/101) |

Ginkgo 원문은 `Ran 101 of 142 Specs`, `82 Passed | 19 Failed | 0 Pending | 41 Skipped`이다. 여기서 skip 41개는 선택된 검증의 명시적 skip 36개와 업스트림이 기본적으로 제외하는 벤치마크 5개다. 벤치마크는 Image 2개, PodSandbox 2개, Container 1개로 inventory에서 이름까지 확인했다. 검증 전체 137개 중 skip과 미실행도 분모에 남겨 두며 G2 통과율을 임의로 높이지 않는다.

### 실패 원인 및 대응 (19개)

| 분류 | 개수 | 개별 시험과 관측된 사유 | 대응 |
|---|---:|---|---|
| Pod PID namespace | 6 | Security Context NamespaceOption `HostIpc is true`, `HostIpc is false`, `PodPID`, `HostNetwork is true`, `HostNetwork is false`, Streaming `portforward in host network`. 모두 sandbox 생성 시 `PID namespace mode POD: shareProcessNamespace is not supported yet` | #134. ADR-006 및 #94 결정 3의 공유 PID namespace 설계 검토 |
| 사용자 설정 | 1 | Security Context `return error if RunAsGroup is set without RunAsUser`. 오류 대신 성공 | `77d1536`에서 CRI 계약대로 명시적 사용자 없이 GID만 지정하는 요청 거부 |
| StopContainer 멱등성 | 1 | Idempotence `StopContainer should not return an error if not found`. NotFound 반환 | `1ea6afa`에서 없는 컨테이너는 성공, 빈 ID와 모호한 prefix 오류 유지 |
| 병렬 이미지 풀 | 1 | Security Context NoNewPrivs `should not allow privilege escalation when true`. 레이어 공개 중 `done` rename ENOENT | `9f708b5`에서 완성 마커와 레이어 동시 공개, 공개 잠금 및 동시 풀 회귀 시험 추가 |
| 종료·회수 | 3 | Container `stopping container`, Idempotence `StopContainer should not return an error if already stopped`는 60초 시험 제한에 도달. Container `execSync with timeout`은 `sleep 4321` 타임아웃 뒤 PID 2가 남았고 Pod 정리도 SIGKILL 뒤 대기 실패 | #135, #121. grace period 및 감독/회수 경계 분석, 필요한 ADR 승인 |
| Attach | 1 | Streaming `attach`. URL 발급·연결 성공 후 `echo hello` stdout 미수신. 로그 경로가 없는 시험 컨테이너의 출력을 버리는 현재 경로와 일치 | #136. 로그 미지정 Attach 및 출력 보관 수명 설계 |
| Localhost seccomp | 2 | Security Context SeccompProfilePath의 Localhost 프로필 적용, SYS_ADMIN hostname 차단. 모두 명시적 `Localhost seccomp profiles is not supported` | #137. 신뢰 경계 및 안전한 파싱 설계 |
| Bidirectional mount | 1 | Container Mount Propagation `rshared` 양방향 전파. `bidirectional mount propagation is not supported` | #138. 호스트 마운트 보안 경계 검토 |
| Image Volume | 3 | Image Volume `image digest in ContainerStatus mounts`, `correctly mount image and enforce read-only`, `valid subPath`. 모두 `mount /mnt/image-volume: the host path must be absolute without ..` | #138. Image Volume의 정상 마운트 경로 및 읽기 전용·GC 설계 |
| 합계 | 19 | | |

환경 전체 실패와 CRI 실패를 구분한다. 설정 드라이브·레이어 다운로드·CNI 기본 연결·실행기·결과 수집은 성공했다. NoNewPrivs 실패는 시험 이미지 누락이 아니라 실제 nok-image의 동시 레이어 공개 오류였다. 종료 제한은 CRI 요청과 업스트림 시험의 동일 60초 제한에서 관측된 것으로, 확인 없이 grace period를 줄이거나 동일 원인으로 단정하지 않는다. PID namespace 관련 6개는 호스트 IPC·네트워크·포트포워딩 동작을 시험하기 전에 샌드박스 생성에서 거절됐다.

### 명시적 skip (36개)

| 업스트림 원문 사유 | 개수 | 범위 |
|---|---:|---|
| NRI socket not configured (use -nri-socket flag) | 13 | NRI 통합 미구현 |
| AppArmor is disabled on this host | 9 | 커널 AppArmor 미사용 |
| no runtime handler found which supports user namespaces | 6 | user namespace 런타임 기능 미지원 |
| runtime does not implement recursive readonly mounts | 4 | recursive readonly mount 미지원 |
| CRI Metrics endpoints not supported by this runtime version | 2 | CRI metrics RPC 미지원 (#94 결정 1) |
| The runtime does not support SupplementalGroupsPolicy feature | 2 | supplemental groups Strict 정책 미지원 |
| 합계 | 36 | #139에서 기능별 범위 및 승인 검토 |

95%에는 최소 131/137개 성공이 필요하다. 첫 실측의 실패 19개를 모두 해결해도 현재 명시적 skip 36개를 그대로 두면 최대 101/137(73.72%)이다. 따라서 작은 호환성 결함 수정 외에도 #139의 기능 범위 결정과 #134~#138의 설계 및 구현이 필요하다. G2 및 #132 완료 조건은 미충족이다.

### 첫 실측 원시 증거 SHA-256

| 파일 | SHA-256 |
|---|---|
| console.log | `7945e403a81f8e0645cdf23691b13b849c4968a6b45b3ada313c694b15e0c8f4` |
| inventory.json | `89421b72cada99aa804e6a62f08d4a99ac00a972434500ddd05d744509c07264` |
| results.json | `9232cc6c6c72f2641cb528de683d09376c5033e81306bb8375638b90cc0dd36a` |
| summary.json | `e7b6621791760ce85f7f9739415c54c71453f219d5fe4ffeeb7ca16d9ef85809` |

## 3. 호환성 수정 후 재검증

### 두 번째 실측 (`9f708b5`)

- [일반 CI 51254568284](https://github.com/NokOS-dev/NokOS/actions/runs/51254568284) 7개 검사 성공. 최소 수정의 회귀 시험 포함.
- [KVM 51254604333](https://github.com/NokOS-dev/NokOS/actions/runs/51254604333) 빌더/crictl, 기존 VM 27개, 클러스터 합류·상태·smoke·정리 성공. 운영 이미지 SHA-256 `d5b6adffc8882e4147d61533442796a1db996cc309a6007c32d19742ed573fac`, 운영 rootfs에 시험 도구·쉘·SSH가 없는 점을 다시 확인했다.
- VM 시험 164.1초, Ginkgo 검증 159.864초, random seed `1798015531`. Ginkgo CLI SHA-256은 첫 실행과 같았다. 전체 종료 마커 및 모든 결과 JSON을 확보했다.

| 항목 | 첫 실측 | 두 번째 실측 |
|---|---:|---:|
| 등록 전체 | 142 | 142 |
| 업스트림 벤치마크 제외 | 5 | 5 |
| 검증 분모 | 137 | 137 |
| 성공 | 82 | 82 |
| 실패 | 19 | 19 |
| 명시적 skip | 36 | 36 |
| 미실행 | 0 | 0 |
| 전체 검증 통과율 | 59.85% | 59.85% |
| 실행 결과 통과율 (참고) | 81.19% | 81.19% |

수정한 RunAsGroup 단독 지정 거부와 존재하지 않는 ID의 StopContainer는 실제 시험에서 성공으로 바뀌었다. 이미 종료된 StopContainer 시험도 이번에는 성공했으나 첫 호출의 60초 문제는 독립적인 원인과 함께 #135에서 계속 조사한다. 첫 실행의 레이어 `done` 공개 경쟁은 두 번째 실행에서 재현되지 않았다. NoNewPrivs의 두 항목은 이번 실행에서 새로운 참조 기록 경쟁에 막혀 해당 보안 동작의 검증까지 도달하지 못했다.

| 두 번째 실행에서 관측된 참조 기록 경쟁 (실패 6개) | 내용 |
|---|---|
| Multiple Containers의 network, container log | `httpd:2.4.39-4`의 동일 참조 기록에 대해 `File exists` 및 `rename ... No such file or directory` |
| NoNewPrivs true, false | `nonewprivs:1.3` 참조 기록의 같은 경쟁 |
| Image Volume digest 보고, read-only mount | `test-image-tag:test` 참조 기록의 같은 경쟁. 실제 볼륨 마운트에는 도달하지 못함 (#138) |

같은 프로세스의 두 이미지 풀이 `nok_common::fs::write_atomic`에서 `.<이름>.tmp.<pid>`를 공유했다. 두 번째 쓰기의 `create_new` 실패 후 정리 코드가 첫 번째 쓰기의 임시 파일까지 제거하는 원인을 확인했다. `e796afc`는 호출마다 고유한 시퀀스를 붙이고 자신이 생성한 임시 파일만 정리한다. 동시에 같은 파일을 쓰는 회귀 시험을 추가했으며 구형 임시 파일 복구 형식도 유지한다. 레지스트리 획득이나 시험 실행 환경의 장애로 분류할 사유가 없는 실제 런타임 결함이다.

두 번째 실행의 명시적 skip 36개 사유는 첫 실행과 동일하다. 총 통과율이 개선되지 않았으므로 G2 완료 기준은 여전히 미충족이다. 후속 이슈 #134~#139는 95% 달성에 필요한 기능·종료·회수·보안 범위를 추적한다.

| 파일 | SHA-256 |
|---|---|
| console.log | `0944a8d449659897675275be8ae3127c569617d252f7bba25685ceef552af1c2` |
| inventory.json | `7300f524541e4cb282f86c9c10de2dff8fd91843f7ffa8ef1aaea7976b05494f` |
| results.json | `467a8c9773cc1a91ea76099a4bbc6eb698eedc3222f21f331dc8c434939bcbfc` |
| summary.json | `a5b801092905bcb1c8d4754dc40a317acf91d84e38e212e2aa61f0d208acd56d` |

### 최종 head 재검증 기록

참조 기록 경쟁 수정 및 보고서 커밋이 포함된 최종 head에서 일반 CI와 KVM 전체를 다시 실행한다. 마지막 실행의 실제 수치, 수정 확인, 성공·실패·skip·미실행의 분모 및 최종 head SHA는 [PR #133](https://github.com/NokOS-dev/NokOS/pull/133)과 [이슈 #132](https://github.com/NokOS-dev/NokOS/issues/132)의 최종 검증 기록에서 확인할 수 있다. 보고서 자체의 커밋을 포함하여 검증하기 때문에 마지막 실행의 결과는 이 PR과 이슈에 연결한다.

## 4. main 통합과 NRI·AppArmor 실측 준비

PR #133의 기준 head `c6dcc1e`에 main `c9be4fa`를 병합했다. 기준 head는 전체 137개 중 성공 86개, 실패 15개, 명시적 skip 36개, 미실행 0개(62.77%)를 기록했다. 36개 중 NRI 소켓 미구성 13개와 AppArmor 비활성 9개가 이번 통합의 비교 대상이다. [기준 KVM 51492682482](https://github.com/NokOS-dev/NokOS/actions/runs/51492682482)

### 비교 기준과 게스트 설정

- [KVM 51561531192](https://github.com/NokOS-dev/NokOS/actions/runs/51561531192)의 `5766265`에서 일반 VM 사례, AppArmor의 커널 집행 및 복구 사례, 클러스터 smoke, 별도 고정 Go Stub의 NRI 수명주기 사례가 성공했다. 이 실행에는 전체 critest 기록이 없다.
- [ADR-024](adr/024-NRI-수명주기-연동.md)의 게스트 NOKCONFIG에 선택적 Stub 두 개를 등록하고 critest에 `--nri-socket=/run/nok/nri/nri.sock`을 준다. main은 인덱스당 승인 이름 하나를 받으므로 고정 v1.37.0 소스의 Stub 등록 이름을 `critest-00`과 `critest-10`으로 맞춘다. 실제 Stub과 Configure·Synchronize, 사례 본문, 어설션은 업스트림 구현을 쓴다. 릴리스 원본과 게스트 빌드의 dry-run에서 이름, 라벨, 파일명·줄 번호 및 선택을 대조한 뒤에만 VM을 띄운다.
- [ADR-025](adr/025-AppArmor-프로필-적용.md)의 배포 방식을 시험 tmpfs에서 재사용한다. nokd 시작 전에 고정 정책 번들을 컴파일하고, CRI 소켓이 준비된 뒤 실제 커널 활성 여부, 두 프로필의 enforcing 상태, 제한된 `sudo` 진입점의 정상 입력 수락 및 변조 입력 거절을 확인한다. 별도 `cri-apparmor` VM 사례에서 라벨, 쓰기 거부·허용, 커널 AVC, Exec 및 재시작 복구 증거를 함께 확인한다.
- 시험 VM은 IPv4 기본 경로와 QEMU IPv6 연결 없이 부팅한다. 기존 2 vCPU·3 GiB, ext4 STATE 4 GiB와 클러스터 종료 뒤 순차 실행을 적용한다. 운영 이미지의 AppArmor·NRI opt-in과 ext4 security xattr 설정은 main의 구현을 쓴다. 시험 parser, 라이브러리와 진입점은 시험 initramfs에만 들어간다.

### 결과 기록 방법

1. [PR #133](https://github.com/NokOS-dev/NokOS/pull/133)의 head SHA에 해당하는 일반 CI와 KVM 실행을 연결한다. KVM은 승인된 브랜치에서 `cluster=true`, `critest=true`로 수동 실행한다. 기존 VM, 클러스터 up·status·smoke·down 및 별도 NRI 사례의 결과도 기록한다.
2. `critest-results`의 두 목록, 실제 결과, 집계와 직렬 콘솔을 대조한다. 142개 등록 중 업스트림 기본 벤치마크 5개를 따로 기록하고 137개에서 성공·실패·skip·미실행 및 131개 기준 충족 여부를 적는다. Ginkgo seed, 병렬 수, suite 오류, 실행 시간, 원본 artifact 및 파일 SHA-256을 함께 남긴다.
3. NRI 13개, AppArmor 9개와 기준의 성공 86개를 항목 단위로 대조한다. guest 준비 오류는 `environment-error.txt`와 콘솔에서 확인하고, 등록·동기화 또는 CRI 동작 실패와 남은 skip은 upstream 결과의 원문으로 기록한다. `kernel-boot-console`의 rootfs manifest와 디스크 SHA-256에서 운영 이미지 구성을 확인한다.

이번 통합 head의 실제 KVM 결과는 실행 완료 뒤 PR에 추가한다. G2 판정에는 통합 head에서 수집한 전체 결과를 사용한다.
