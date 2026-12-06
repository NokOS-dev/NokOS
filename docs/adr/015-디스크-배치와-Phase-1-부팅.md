# ADR-015: 디스크 배치와 Phase 1 부팅

- 상태: 승인됨
- 날짜: 2026-12-07
- 결정자: hp657

## 배경

WBS 1.9는 rootfs를 erofs로 만들고 GPT 디스크 이미지를 조립한다. Phase 1의 산출물은 "QEMU(UEFI)에서 부팅되는 디스크 이미지"다(계획서 9장).

ADR-010은 최종 구조를 정했다.

- ESP: UKI-A/B
- ROOT-A/B: erofs
- VERITY-A/B
- STATE

하지만 A/B, dm-verity, UKI 서명, 부팅 평가는 Phase 4 작업이다. 그래서 다음을 정해야 한다.

- Phase 1 디스크를 어떤 배치로 만들까. STATE는 첫 부팅 때 디스크 끝까지 늘어나므로(ADR-014), 한 번 설치된 노드는 나중에 그 앞에 파티션을 끼워 넣을 수 없다.
- UKI 없이 무엇으로 부팅할까.
- 루트를 어떻게 마운트할까.
- 디스크 이미지에 들어가는 GPL 바이너리(커널, e2fsprogs)의 소스를 어떻게 제공할까.
- 커널 설정 원칙. 계획서 5.1은 `CONFIG_MODULES=n`을 기본으로 한다.

## 고려한 선택지

디스크 배치:

1. **ADR-010의 최종 배치를 지금 만들고, Phase 1에서 쓰지 않는 칸은 비워 둔다** — Phase 4에서 배치를 바꾸지 않음 / 디스크가 약 2.4GiB로 커짐(빈 곳이 많은 sparse 파일이라 실제 크기는 작음)
2. **ESP, ROOT, STATE만 만든다** — 디스크가 작음 / Phase 4에서 이미 설치된 노드의 배치를 바꿀 수 없음

부팅 방법(QEMU와 OVMF 기준):

1. **UKI(systemd-stub)** — ADR-010의 최종 모습 / systemd-stub(LGPL-2.1+)이 이미지에 들어감. 서명 없는 UKI는 Phase 1에서 얻는 것이 적음
2. **systemd-boot** — 부팅 평가 기능이 있음 / Phase 1에서 쓸 기능이 없고, LGPL 바이너리가 더 들어감
3. **커널 EFI stub을 ESP의 기본 경로에 바로 둔다** — 외부 바이너리가 없음. Phase 4에서 이 파일만 바꾸면 됨 / 펌웨어가 인자를 넘기지 않으므로 커맨드라인을 커널에 넣어야 함
4. **QEMU `-kernel`로 커널을 주고 루트만 디스크에서 읽는다** — 가장 쉬움 / UEFI 디스크 부팅을 확인하지 못해 Phase 1 산출물을 채우지 못함

루트 마운트:

1. **initramfs 없이 커널이 erofs를 바로 마운트** — 부팅 단계가 하나 줄어듦. 계획서 5.1의 방향(`dm-mod.create`)과 맞음 / 루트를 찾지 못하면 커널 패닉
2. **작은 initramfs를 둔다** — 루트를 찾는 일을 사용자 공간에서 처리 / 부팅 단계와 이미지 조립이 늘어남

## 결정

### 1. 디스크 배치

ADR-010의 최종 배치를 지금 만들고, Phase 1에서 쓰지 않는 칸은 0으로 비워 둔다(선택지 1). 유형 GUID는 Discoverable Partitions Specification을 따른다.

| 순서 | 파티션 | GPT 이름 | 유형 GUID (x86_64) | 크기 | Phase 1 내용 |
|---|---|---|---|---|---|
| 1 | ESP | `esp` | `c12a7328-f81f-11d2-ba4b-00a0c93ec93b` | 256MiB | FAT32, 커널 |
| 2 | ROOT-A | `nok-root-a` | `4f68bce3-e8cd-4db1-96e7-fbcaf984b709` | 1GiB | erofs rootfs |
| 3 | ROOT-B | `nok-root-b` | `4f68bce3-e8cd-4db1-96e7-fbcaf984b709` | 1GiB | 비움 |
| 4 | VERITY-A | `nok-verity-a` | `2c7357ed-ebd2-46d9-aec1-23d437ec2bf5` | 64MiB | 비움 |
| 5 | VERITY-B | `nok-verity-b` | `2c7357ed-ebd2-46d9-aec1-23d437ec2bf5` | 64MiB | 비움 |
| 6 | STATE | `nok-state` | `4d21b016-b534-45c2-a9fb-5c16e091fd2d` | 64MiB, 첫 부팅 때 늘어남 | 비움 (ADR-014) |

- 모든 파티션은 1MiB 경계에 맞춘다. STATE는 항상 마지막이다(ADR-014).
- 디스크 GUID와 파티션 GUID는 고정한 상수로 둔다. 같은 입력이면 같은 이미지가 나와야 하기 때문이다.
- aarch64는 ROOT와 VERITY에 DPS의 aarch64 유형 GUID를 쓴다. 배치는 같다. aarch64 디스크는 나중에 만든다.

### 2. Phase 1 부팅: 커널 EFI stub

커널(EFI stub)을 ESP의 `\EFI\BOOT\BOOTX64.EFI`에 바로 둔다(선택지 3). 부트로더와 UKI는 Phase 4에서 정한다.

- 커맨드라인은 하드웨어 프로필 조각(`kernel/profiles/virt-x86_64.config`)에 넣는다.
  - `CONFIG_CMDLINE_BOOL=y`와 `CONFIG_CMDLINE`을 쓰고, `CONFIG_CMDLINE_OVERRIDE`는 끈다.
  - x86에서는 내장 인자 뒤에 부트로더가 준 인자(QEMU `-append`)가 붙는다. 그래서 `-kernel`과 initramfs로 부팅하는 기존 시험도 지금처럼 인자를 더할 수 있다.
  - initramfs에 `/init`이 있으면 커널은 루트를 마운트하지 않는다. 그래서 기존 시험에서는 내장된 `root=`, `init=`, `rootwait`가 쓰이지 않는다. 구현할 때 기존 시험이 그대로 통과하는지, 콘솔에 루트 마운트 시도가 없는지 확인한다.
- OVMF는 시험에만 쓰고 이미지에는 넣지 않는다. 빌더 Dockerfile에서 버전과 sha256을 고정해 받는다.
- Phase 4에서 UKI나 부트로더를 쓰게 되면 ESP의 파일만 바뀐다. 파티션 배치는 그대로다. 커맨드라인은 그때 UKI로 옮기고, 커널에 넣은 커맨드라인은 다시 정한다.

### 3. 루트 마운트: initramfs 없음

커널이 erofs 루트를 바로 마운트한다(선택지 1). 내장 커맨드라인은 다음과 같다.

```text
console=ttyS0 root=PARTLABEL=nok-root-a rootfstype=erofs ro rootwait init=/usr/bin/nok-init
```

- 루트는 UUID 대신 GPT 이름으로 찾는다. 그래야 커널 설정이 디스크의 GUID에 묶이지 않는다.
- 이미지에는 마운트 지점(`/proc /sys /dev /run /tmp /var`)을 미리 둔다. 읽기 전용 루트에는 디렉터리를 만들 수 없기 때문이다.
- 쓰는 곳은 모두 tmpfs(`/run`, `/tmp`)나 STATE(`/var`)다. nok-init은 시작할 때 루트 파일시스템 종류를 로그로 남기는 것 말고는 바뀌지 않는다.
- Phase 4에서는 `dm-mod.create`로 initramfs 없이 verity 장치를 만든다(계획서 5.1).

### 4. 커널은 모놀리식

계획서 5.1의 "모듈 금지" 원칙을 그대로 따른다.

- `CONFIG_MODULES`는 계속 끈다. 필요한 기능은 모두 `=y`로 커널에 넣는다.
- `cargo xtask kernel`의 설정 검사에 다음을 더한다. 최종 `.config`에 `=m` 항목이 하나라도 있거나 `CONFIG_MODULES=y`이면 실패한다.
- 하드웨어 프로필이 늘면 그 프로필에 필요한 드라이버를 프로필별 설정 조각(`kernel/profiles/<프로필>.config`)에 `=y`로 더한다. 공통 조각(`kernel/base.config`)에는 모든 프로필에 필요한 기능만 둔다.
- 계획서 5.1은 꼭 필요할 때 서명된 모듈을 허용하는 여지를 두었다. 그런 경우가 생기면 새 ADR로 정한다.

### 5. GPL 소스 제공

디스크 이미지에는 GPL-2 바이너리 두 가지가 들어간다.

- ESP의 Linux 커널
- rootfs의 e2fsprogs(mke2fs, e2fsck, resize2fs, ADR-014)

다음처럼 제공한다.

- 이미지 안의 `/usr/share/licenses/`에는 라이선스 전문과 고지만 둔다.
- `cargo xtask disk`는 디스크 이미지 옆에 `sources/`를 만든다.
  - 커널 소스 tarball(`cargo xtask kernel`이 sha256으로 고정한 것)과 설정 조각
  - e2fsprogs 소스 tarball과 NOTICE
  - 우리가 더한 패치가 있으면 그것도 넣는다.
- 이미지를 배포할 때 `sources/`도 함께 올린다. 서면 제공 약속은 쓰지 않는다(ADR-014와 같음).
- 저장소가 비공개인 동안에도, 이미지를 밖에 주는 순간 이 의무가 생긴다.

### ADR-010, ADR-013과의 관계

이 ADR은 두 ADR을 대체하지 않고 보충한다.

| ADR | 그대로인 것 | 이 ADR이 더하는 것 |
|---|---|---|
| ADR-010 | 최종 구조(ESP의 UKI-A/B, ROOT-A/B, VERITY-A/B, STATE)와 Phase 4의 업데이트 방식 | 파티션 크기, 순서, 이름. Phase 1에서는 UKI 대신 커널 EFI stub과 내장 커맨드라인으로 부팅하는 중간 단계 |
| ADR-013 | 유저스페이스 Apache-2.0, 서드파티 바이너리의 고지는 SBOM과 함께 제공 | 커널 소스도 제공 대상임을 적음. 디스크 이미지 옆에 `sources/`로 제공 |

## 결과

- **쉬워지는 것:**
  - Phase 4에서 디스크 배치를 바꾸지 않고 B 슬롯과 verity를 채울 수 있다.
  - Phase 1 이미지에 외부 부트 바이너리가 없어서 라이선스 의무가 커널과 e2fsprogs뿐이다.
  - 모듈이 없으므로 모듈 서명과 적재 경로를 신경 쓰지 않아도 된다.
- **어려워지는 것:**
  - 디스크 이미지의 최소 크기가 약 2.4GiB다.
  - 커맨드라인이 커널 설정에 들어가므로, 바꾸려면 커널을 다시 빌드해야 한다.
  - Phase 1에서는 서명과 무결성 검증이 없다. Phase 4 전까지 이 이미지는 개발과 시험용이다.
- **이후 할 일:**
  - WBS 1.9에서 `cargo xtask rootfs`, `cargo xtask disk`, `cargo xtask ovmf`, `cargo xtask vm --uefi`, 디스크 부팅 시험 3개, 재현성 검사, 커널 설정 검사를 만든다.
  - Phase 4에서 UKI·부트로더, dm-verity, 부팅 평가를 정할 때 2번과 3번 결정을 다시 본다.
  - aarch64 디스크는 aarch64 커널 프로필을 만들 때 함께 한다.

## 참고

- 이슈 #40 (WBS 1.9)
- [개발 계획서](../plan.md) 5.1, 5.10, 8장, 9장
- [ADR-010](010-부팅과-업데이트.md), [ADR-013](013-라이선스.md), [ADR-014](014-상태-파티션-준비.md)
- [Discoverable Partitions Specification](https://uapi-group.org/specifications/specs/discoverable_partitions_specification/)
