# ADR-025: AppArmor 프로필 적용

- 상태: 제안됨
- 날짜: 2026-12-24
- 결정자: 저장소 관리자 승인 대기

## 배경

[ADR-022](022-G2-CRI-적합성-범위.md)는 G2에서 critest 137개 중 실제 성공 131개를 요구한다. #133 기준 실측에서 AppArmor 9개는 모두 커널 AppArmor 비활성으로 skip됐다. 현재 NokOS는 tinyconfig에 `kernel/base.config`와 `virt-x86_64.config`를 병합하고 olddefconfig를 거친다. 두 조각은 SECURITY, SECURITYFS, Landlock, lockdown 및 BPF LSM 설정을 포함하지만 AppArmor 또는 CONFIG_LSM을 명시하지 않는다. Linux 6.18.66의 SECURITY_APPARMOR 기본값은 n이며 SECURITY와 NET을 요구하고 AUDIT, SECURITY_PATH, SECURITYFS 및 SECURITY_NETWORK를 선택한다. 초기 마운트에도 securityfs가 없다. CONFIG_SECURITYFS만으로 정책 경로나 LSM이 활성화되지 않는다. [기준 실측](https://github.com/NokOS-dev/NokOS/actions/runs/51492682482) · [커널 Kconfig](https://github.com/gregkh/linux/blob/v6.18.66/security/apparmor/Kconfig) · [현재 마운트](https://github.com/NokOS-dev/NokOS/blob/c6dcc1e1b347271b8773b7f05633707183fd1052/crates/nok-init/src/mounts.rs#L32-L54)

현재 CRI 변환은 구조화된 AppArmor Localhost를 거절하고, legacy 필드는 런타임 프로필로 변환하지 않는다. `nok-runtime`의 Create/Start/Exec 도우미도 AppArmor 전환을 하지 않는다. 이 검토는 [ADR-024](024-NRI-수명주기-연동.md)에 기록한 동일 소스와 릴리스 SHA-256을 확인한 결과다. 기능을 활성화한 실측은 아직 없다. [현재 CONTAINER 변환](https://github.com/NokOS-dev/NokOS/blob/c6dcc1e1b347271b8773b7f05633707183fd1052/crates/nok-cri/src/containers/convert.rs#L440-L472)

## 실제 시험 전제

고정 cri-tools v1.37.0의 AppArmor `BeforeEach`는 게스트의 `/sys/module/apparmor/parameters/enabled`를 프로세스당 한 번 읽는다. 읽기 성공, 길이 2바이트 이상, 첫 바이트 `Y`가 아니면 9개 모두 skip된다. 조건을 통과한 뒤 매 사례마다 `/tmp/apparmor…`에 정책을 쓰고 `sudo apparmor_parser -r -W <파일>`을 실행한다. `sudo`는 PATH 검색을 하며 명령 오류 또는 비어 있지 않은 stderr는 setup 실패다. parser, securityfs, include, 권한, cache 경로가 빠진 상태에서 커널 검사만 통과하면 skip이 실패로 바뀐다. 테스트는 두 프로필 이름을 반복해 적재하고 소스 임시 파일만 지운다. guest가 내려갈 때 정책 상태를 폐기한다. [게이트](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/pkg/validate/apparmor_linux.go#L34-L87) · [프로필 적재](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/pkg/validate/apparmor_linux.go#L275-L308)

| 사례 | 요청 필드와 기대 결과 |
|---|---|
| 1 · L103 | legacy `localhost/non-existent-profile`은 Create 오류와 빈 ID |
| 2 · L111 | legacy deny-write는 Create·Start 성공 후 `touch /tmp/foo` 종료 코드 nonzero |
| 3 · L119 | legacy audit-write는 Create·Start 성공 후 종료 코드 0 |
| 4 · L142 | 새 Localhost의 미적재 이름은 Create 오류와 빈 ID |
| 5 · L153 | 새 Localhost deny-write는 Create·Start 성공 후 종료 코드 nonzero |
| 6 · L164 | 새 Localhost audit-write는 Create·Start 성공 후 종료 코드 0 |
| 7 · L190 | 두 필드 모두 미적재 이름이면 Create 오류와 빈 ID |
| 8 · L202 | legacy 미적재 + 새 deny-write에서는 새 필드가 우선되고 종료 코드 nonzero |
| 9 · L214 | legacy 미적재 + 새 audit-write에서는 새 필드가 우선되고 종료 코드 0 |

행 번호는 고정 [apparmor_linux.go](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/pkg/validate/apparmor_linux.go)의 It 위치다. 공통 게이트 이후 추가 skip 분기는 **0개**다. 누락 프로필 오류만 반환하면 음성 사례 3개가 우연히 통과할 수 있고, 설정 실패로 생긴 nonzero도 deny-write로 오인될 수 있다. profile 라벨 및 실제 쓰기 거부·허용·감사 여부를 별도 실험으로 확인한다. 소스 기준 상한은 **9/9**다.

### 시험 적재 도구의 실제 의존성

Debian bookworm `apparmor_3.0.8-3_amd64.deb`를 임시 디렉터리에 내려받아 배포 SHA-256 `8185d7f9c14618bca0e0230f71b33f87a316182e35f569b4f25e1159904778b2`와 대조했다. 패키지 안 `/sbin/apparmor_parser`의 ELF를 실행 없이 검사했다. interpreter는 `/lib64/ld-linux-x86-64.so.2`, 직접 NEEDED는 `libc.so.6`과 `ld-linux-x86-64.so.2`, 최고 GLIBC 심볼 버전은 2.36이다. 현재 시험 initramfs에 같은 SONAME의 고정 bookworm loader와 libc가 들어 있다. 후보 재사용에는 실제 guest 기동과 Linux 6.18.66의 정책 ABI 호환 확인이 남아 있다. 전체 패키지를 설치할 필요는 없다. [Debian 아카이브](https://packages.debian.org/bookworm/amd64/apparmor/download) · [현행 시험 도구 추출](https://github.com/NokOS-dev/NokOS/blob/c6dcc1e1b347271b8773b7f05633707183fd1052/xtask/src/test_critest/host_tools.rs)

두 프로필은 `tunables/global`, `abstractions/base`를 include한다. 패키지의 전자는 `home`, `multiarch`, `proc`, `kernelvars` 등을, 후자는 `abstractions/crypto` 등의 하위 파일을 읽는다. 승인 뒤 전체 include 전이 집합을 같은 버전으로 고정하고 root 전용 시험 디렉터리에 배치한다. parser는 `-W`로 쓰기 쉬운 정책 cache 경로가 필요하므로 시험 tmpfs에 전용 cache를 두고 `-T`로 이전 cache 읽기를 막는다. 정책 적재는 `/sys/kernel/security/apparmor`와 신뢰된 `CAP_MAC_ADMIN` 작업을 필요로 한다. [parser 옵션과 권한](https://manpages.debian.org/bookworm/apparmor/apparmor_parser.8.en.html)

## 고려한 선택지

1. **커널 LSM과 신뢰된 빌드 정책, Rust 런타임의 라벨 선택을 분리.** 운영은 미리 컴파일된 정책을 승인된 OS 이미지와 ABI manifest로 전달하고 신뢰된 초기 적재자가 읽는다. 테스트는 별도의 root 전용 진입점이 고정 parser를 실제 실행한다. musl 운영 이미지에 glibc·sudo·셸이 필요 없다.
2. **운영에도 parser/프로필 관리 서비스 추가.** 동적 정책은 쉬워지지만 실행기·공유 라이브러리·정책 채널 및 장애 표면을 확대한다. 별도 운영 ADR이 필요하다.
3. **AppArmor 보류.** 운영 변화는 없으나 User namespace도 보류하면 전체 상한 122/137이다. 커널 또는 소켓과 무관하게 프로필 적용 경로가 필요하다.

## 결정 제안

선택지 1을 우선 승인받는다. 커널의 AppArmor 활성 순서는 실제 유효 `CONFIG_LSM`과 securityfs의 `/sys/kernel/security/lsm`에서 확인한다. 예컨대 `DEFAULT_SECURITY_DAC` 분기에서는 CONFIG_LSM 기본 문자열에 AppArmor가 없을 수 있다. 기존 Landlock·lockdown·BPF LSM을 보존하고 AppArmor의 exclusive major LSM 성격 때문에 SELinux·Smack 동시 활성화를 가정하지 않는다. 커널 설정, guest 및 운영 부팅 변경의 적용 여부는 이 ADR과 확인 실험 뒤 결정한다. [Linux LSM 문서](https://docs.kernel.org/admin-guide/LSM/apparmor.html) · [v6.18.66 LSM 순서](https://github.com/gregkh/linux/blob/v6.18.66/security/Kconfig#L270-L283) · [v6.18.66 AppArmor 등록](https://github.com/gregkh/linux/blob/v6.18.66/security/apparmor/lsm.c#L2590-L2596)

- **운영 기본값과 프로필 공급.** opt-in 전에는 누락된 AppArmor 필드의 기존 동작을 유지하며 명시된 보호 요청을 무시해 성공시킬 수 없다. opt-in 시 관리자 승인 bundle로 적재한 runtime 기본 프로필을 기본값으로 사용하고, `RuntimeDefault`에 진짜 설정된 정책이 없으면 fail closed한다. 부팅 시 정책 manifest의 커널 ABI와 내용 해시를 확인하고 신뢰된 적재 경로에서만 securityfs를 쓴다. 초기 운영 버전은 검증된 버전명 프로필을 사용하며 실행 중 교체·제거를 피하고 승인된 OS 갱신 및 drain으로 전환한다. 컨테이너에 policy 제어 mount/파일을 노출하지 않는다. 외부 LSM 제약을 약화시키기 위한 privileged 설정은 지원 범위 바깥이며 운영 privileged는 기존 호스트 신뢰 경계로 취급한다. [ADR-001](001-언어와-빌드-방식.md) · [ADR-011](011-관리-방식.md)
- **CRI 해석.** 구조화된 필드가 존재하면 legacy보다 우선해 enum과 참조를 검증한다. legacy만 있으면 `runtime/default`, `unconfined`, `localhost/<name>`을 해석한다. 새 Localhost의 실제 테스트는 `localhost/<name>`을 넣으므로 단일 접두어를 허용하고 등록된 단순 프로필 이름으로 정규화한다. 일반 이름도 허용하되 파일 경로, 다른 AppArmor 정책 namespace, 스택 표현, 허용 정책 밖의 이름은 거절한다. 잘못된 enum/중복 접두어/지원하지 않는 sandbox 프로필을 무시하지 않는다. Sandbox에서도 구조화된 AppArmor 필드가 존재하므로, 상주 프로세스 없는 기본 sandbox의 의미를 실험에서 결정하고 최초 지원 범위를 컨테이너·exec로 한정할 때는 sandbox 정책 요청에 명시 오류를 반환한다. `Unconfined`와 CRI privileged는 런타임이 새 프로필을 부과하지 않는 경로로 처리하고 기존 호스트 라벨을 해제하지 않는다. [고정 CRI proto](https://github.com/NokOS-dev/NokOS/blob/c6dcc1e1b347271b8773b7f05633707183fd1052/crates/nok-cri/proto/runtime/v1/api.proto#L1047-L1111)
- **전환과 실패.** 기존 준비 도우미가 검증된 자기 proc attr의 AppArmor 전용 exec 인터페이스를 사용해 Create의 ready 응답 전 label을 예약하는 경로를 검증한다. 처음부터 없는 이름이나 예약 실패는 Create에서 오류를 내고 생성 자원을 rollback한다. 이미 전환을 예약한 프로필이 바뀌었거나 exec 전환에 실패하면 workload를 무라벨로 실행하지 않고 기존 종료 기록·정리 경로로 오류를 남긴다. Start가 exec 성공을 보장하도록 응답을 바꾸는 문제는 [ADR-023 제안](https://github.com/NokOS-dev/NokOS/blob/4de4b3860b861d59b44c7ac4663bfadeef6cb427/docs/adr/023-CRI-%EC%8B%9C%EC%9E%91%EA%B3%BC-Exec-%ED%9A%8C%EC%88%98.md)의 승인 범위다. Exec/ExecSync에는 살아 있는 컨테이너와 결합된 동일한 검증 정책을 적용한다. pivot/setns 이후 컨테이너가 제공하는 가짜 proc 경로를 신뢰하지 않는다. exec 도우미에서 자식으로 전달되는 라벨 및 capability 축소, no_new_privs, seccomp 적용 순서를 x86_64에서 실행 검증한다. 기존 seccomp·capability 제약을 완화하지 않는다. [ADR-004](004-OCI-런타임-구현.md) · [LSM proc attr](https://docs.kernel.org/userspace-api/lsm.html) · [v6.18.66 전환 구현](https://github.com/gregkh/linux/blob/v6.18.66/security/apparmor/domain.c#L1483-L1632)
- **복구.** 실제 사용 프로필의 정규 이름과 번들 세대를 런타임 상태에 기록한다. nokd 재시작은 커널 라벨을 존중하며 기록과 실제 라벨이 맞는지 검증한다. 기존 workload를 무라벨로 다시 실행하거나 커널 정책을 내리지 않는다. 정책 공급이 깨지면 새 정책 필요 Create/Exec를 명확히 실패시켜도 Stop/Remove와 조회는 계속 제공한다. 정식 정책이 없는 이전 버전의 record는 마이그레이션으로 관리자 정책을 약화하지 않게 처리한다. trusted bundle/관리자 이외에는 정책 교체·제거 API를 제공하지 않는다.

## 검증 및 결과

1. 승인 뒤 고정 kernel config와 부팅한 guest에서 LSM 순서, sysfs의 `Y`, securityfs와 정책 ABI, 기존 LSM 공존과 kernel/image 메모리 영향을 확인한다. 현재 2 vCPU·3 GiB VM과 10GB 서버 한도에서 진행하며 `/sys/kernel/security`의 정책 쓰기 기능은 guest 호스트 경계에만 둔다.
2. 시험 전용 `sudo` 진입점은 root 테스트 프로세스에서 고정된 `apparmor_parser -r -W /tmp/apparmor…` 형태만 받아 실제 parser를 절대 경로로 실행한다. root 소유 regular file을 심볼릭 링크 없이 열고 제한된 크기 및 고정 시험 정책 내용의 해시를 검증한 뒤 전용 작업 경로에 전달한다. 필요하면 고정 include/cache 옵션을 덧붙이고 exit/stderr를 그대로 전달한다. 임의 명령 실행·setuid·일반 sudo 설정은 필요 없다. 두 Ginkgo worker가 같은 정책을 교체하므로 전용 lock으로 적재를 직렬화하고 같은 내용만 허용한다. 고정 parser·include·권한·ABI 또는 guest LSM 적재 검증이 실패하면 시험 환경 오류와 해당 spec 결과를 함께 기록한다. 적재·환경이 정상인데 프로필 적용과 CRI 동작이 어긋나면 기능 실패로 분류한다. 운영 rootfs 및 배포물에 parser·glibc·시험 진입점·셸·SSH가 들어가지 않는지 manifest를 확인한다.
3. POSIX 명령의 exit code 외에 실제 workload/AppArmor 라벨, deny 경로에서 쓰기 실패/파일 부재, audit 경로에서 쓰기 성공/감사 로그와 기존 보안 동작을 확인한다. 구조화 필드 우선, 미적재 이름의 Create 오류, 기본 및 unconfined/privileged, 한 번의 실제 Exec/ExecSync 전환, 정책이 사라졌을 때 fail closed, nokd 강제 종료 복구, 설정 오류와 안전한 종료를 검증한다. 9개 본문 각각의 성공과 실측 전체 137개의 성공·실패·skip·미실행, 환경 오류를 별도로 기록한다. 실제 적재 및 전환, 기존 86개 회귀, boot·cluster smoke, 배포 이미지·메모리는 미실측이다.

### 131개 가능성

[ADR-022](022-G2-CRI-적합성-범위.md)의 User namespace 6개 보류를 적용하면 최대 성공은 **131/137(95.62%)**다. NRI의 조건부 5개 skip은 구현으로 피할 수 있고 AppArmor는 공통 게이트 이후 남는 skip이 없다. 다만 아래는 성공의 산술 상한이며 신규 기능의 실제 성공을 전제한 값이다.

| 조건 | 추가로 남는 비성공 | 상한 |
|---|---:|---:|
| User namespace만 보류 | 0 | 131 |
| NRI·AppArmor만 실제 성공, 기존 실패 15개 및 나머지 skip 8개 유지 | 23 | 108 |
| NRI 이름 누락 두 사례, 또는 Sync 유실 두 사례 | 2 | 129 |
| NRI의 다섯 조건부 skip이 전부 남음 | 5 | 126 |
| NRI 소켓 미구성 유지 | 13 | 118 |
| AppArmor 공통 게이트 비활성 또는 적재 불능 | 9 | 122 |
| 추가 skip·실패·미실행 어느 쪽이든 한 건 | 1 | 130 |

NRI·AppArmor가 22개 모두 성공해도 다른 미지원 8개(RRO 4·CRI Metrics 2·SupplementalGroupsPolicy 2)와 기존 실패 15개를 해결해야 한다. Image Volume 일부 구현은 상태의 digest 필드 누락, 마운트 미표시, R/O·subPath 처리 누락에서 추가 skip으로 전환될 수 있다. 기존 성공 86개 중 한 개의 회귀, 종료 경합과 Exec 회수 한 건의 남은 실패도 여유 0을 넘긴다. User namespace를 앞당길 경우에도 6개는 개선 상한이다. 그 중 호스트 ID-mapped mount 검사가 실패하면 한 건이 여전히 skip될 수 있다. 초기 재현에서 131이 불가능해지는 증거가 나오면 ADR-022의 범위 결정을 다시 검토하며 현재 137/131 기준은 유지한다. [Image Volume 조건부 skip](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/pkg/validate/image_volume.go) · [User namespace 검증](https://github.com/kubernetes-sigs/cri-tools/blob/13496db06e3f6636a0855977dd86344698dfc501/pkg/validate/security_context_linux.go#L1049-L1224)

## 참고

- [ADR-022 및 범위 승인](https://github.com/NokOS-dev/NokOS/pull/140) · [#139](https://github.com/NokOS-dev/NokOS/issues/139) · [#133 기준 실측](https://github.com/NokOS-dev/NokOS/actions/runs/51492682482)
